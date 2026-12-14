mod dialogs;
mod edit_player;
mod editor;
mod markers;
mod player;
mod source_table;
mod sources;
mod timeline;
mod transport_keys;
mod workspace;

use cliptit_core::{ApiServer, CoreError, Engine, ErrorCode, RecoveryEntry, Snapshot, format_time};
use rune::{
    AppSpec, CloseResponse, Color, Cx, El, Key, KeyEvent, Player, PlayerState, QuitReason,
    QuitResponse, TextEdit, TextStyle, Tx, Waker, col, el, row, text,
};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, TryRecvError},
    },
    thread,
};

const FONT: &[u8] = include_bytes!("../../../assets/fonts/IBMPlexSans.ttf");
const BG: &str = "#101215";
const PANEL: &str = "#16191e";
const SURFACE: &str = "#1c2026";
const LINE: &str = "#2a3038";
const INK: &str = "#e4e9ee";
const MUTED: &str = "#8995a5";
const CYAN: &str = "#71ded5";
const AMBER: &str = "#eec780";

fn c(value: &str) -> Color {
    rune::color::hex(value).expect("valid theme color")
}
fn label(value: impl Into<String>, size: f32, color: &str) -> El {
    text(value)
        .font(TextStyle::new(size, 450.0))
        .color(c(color))
}
fn wrapped_label(value: impl Into<String>, size: f32, color: &str) -> El {
    label(value, size, color)
        .wrap_anywhere()
        .w_full()
        .min_w(0.0)
}
fn row_label(value: impl Into<String>, size: f32, color: &str) -> El {
    label(value, size, color)
        .wrap_anywhere()
        .grow(1.0)
        .shrink()
        .min_w(0.0)
}
fn mono(value: impl Into<String>, size: f32, color: &str) -> El {
    text(value)
        .font(TextStyle::new(size, 450.0).mono())
        .color(c(color))
}
fn wrapped_mono(value: impl Into<String>, size: f32, color: &str) -> El {
    mono(value, size, color).wrap_anywhere().w_full().min_w(0.0)
}
fn button(
    key: impl Into<String>,
    title: &str,
    active: bool,
    action: impl Fn(&mut State) + 'static,
) -> El {
    action_button(key, title, active, true, action)
}
/// A button that can be visually and interactively disabled without losing its label.
fn action_button(
    key: impl Into<String>,
    title: &str,
    active: bool,
    enabled: bool,
    action: impl Fn(&mut State) + 'static,
) -> El {
    action_button_tx(key, title, active, enabled, move |s, _| action(s))
}

fn action_button_tx(
    key: impl Into<String>,
    title: &str,
    active: bool,
    enabled: bool,
    action: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    let mut control = el()
        .key(key.into())
        .role("button")
        .label(title)
        .focusable(enabled)
        .disabled(!enabled)
        .h(28.0)
        .min_w(0.0)
        .px(10.0)
        .center_y()
        .radius(4.0)
        .fill(c(if active && enabled {
            "#24413f"
        } else {
            SURFACE
        }))
        .border(1.0, c(if active && enabled { "#3f706c" } else { LINE }))
        .child(
            label(
                title,
                11.0,
                if !enabled {
                    MUTED
                } else if active {
                    CYAN
                } else {
                    INK
                },
            )
            .truncate(),
        );
    if enabled {
        let action = std::rc::Rc::new(action);
        let press = action.clone();
        control = control
            .hover(c(INK).alpha(0.06))
            .press_scale(0.97)
            .on_press(move |s: &mut State, tx: &mut Tx| press(s, tx))
            .on_key(move |s: &mut State, event: &KeyEvent, tx: &mut Tx| {
                if event.key == Key::Enter && event.mods == rune::Mods::default() {
                    if !tx.key_repeat() {
                        action(s, tx);
                    }
                    return true;
                }
                false
            });
    }
    control
}
/// A button whose action can also issue window requests, such as quitting.
fn button_tx(
    key: impl Into<String>,
    title: &str,
    active: bool,
    action: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    action_button_tx(key, title, active, true, action)
}
fn divider() -> El {
    el().w_full().h(1.0).fill(c(LINE))
}
fn section(title: &str, detail: &str) -> El {
    row()
        .w_full()
        .h(34.0)
        .px(14.0)
        .gap(8.0)
        .center_y()
        .justify_between()
        .child(
            label(title, 10.0, MUTED)
                .font(TextStyle::new(10.0, 600.0).tracking(1.2))
                .truncate()
                .min_w(0.0),
        )
        .child(mono(detail, 10.0, MUTED).truncate())
}

struct Boot {
    engine: Engine,
    server: Option<ApiServer>,
    settings_path: PathBuf,
    startup_error: Option<String>,
}
thread_local! { static BOOT: RefCell<Option<Boot>> = const { RefCell::new(None) }; }

#[derive(Clone, Copy, PartialEq)]
enum Dialog {
    Export(u64),
    Subtitle,
    Import,
    Settings,
    Setup,
    /// Marker text and color editor. `State::marker_draft` holds the marker.
    Marker,
}

/// A decision the user must make before the core runs a destructive action.
enum Confirm {
    DeleteClip {
        id: String,
        revision: u64,
    },
    /// The core refused to replace unsaved work. Retry the command on approval.
    Replace {
        command: Value,
        unsaved: bool,
        active_jobs: u64,
    },
    Quit {
        unsaved: bool,
        active_jobs: u64,
    },
    Recover(Vec<RecoveryEntry>),
}

fn unsaved_work(error: &CoreError) -> Option<(bool, u64)> {
    let details = error.details.as_ref()?;
    (error.code == ErrorCode::Conflict && details["reason"] == "unsaved_work").then(|| {
        (
            details["unsaved_changes"].as_bool().unwrap_or(false),
            details["active_jobs"].as_u64().unwrap_or(0),
        )
    })
}

/// Add the explicit discard policy to a refused project replacement.
fn with_discard(mut command: Value) -> Value {
    let target = if command["command"] == "start_job" {
        &mut command["request"]
    } else {
        &mut command
    };
    if let Some(object) = target.as_object_mut() {
        object.insert("discard_unsaved".into(), Value::Bool(true));
    }
    command
}

/// One setup check running the shared core check off the UI thread.
/// Dropping it cancels the check and joins the worker, so the helper group
/// cannot outlive the window.
struct SetupCheck {
    cancel: Arc<AtomicBool>,
    result: mpsc::Receiver<Result<Value, CoreError>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl SetupCheck {
    fn start(engine: Engine, waker: Option<Waker>) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        let (sender, result) = mpsc::channel();
        let flag = cancel.clone();
        // A failed spawn drops the sender. try_result then reports the failure.
        let worker = thread::Builder::new()
            .name("cliptit-setup-check".into())
            .spawn(move || {
                let _ = sender.send(engine.check_setup_cancellable(&flag));
                if let Some(wake) = waker {
                    wake();
                }
            })
            .ok();
        Self {
            cancel,
            result,
            worker,
        }
    }
    fn try_result(&self) -> Option<Result<Value, CoreError>> {
        match self.result.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(CoreError::new(
                ErrorCode::Io,
                "The setup check stopped before it returned a report",
            ))),
        }
    }
}

impl Drop for SetupCheck {
    fn drop(&mut self) {
        // The core check polls this flag every 10 ms and kills its helper group.
        self.cancel.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// One dependency installation running the shared core installer off the UI thread.
/// Dropping it cancels the install and joins the worker, so child processes
/// cannot outlive the window.
struct DependencyInstall {
    feature: &'static str,
    title: &'static str,
    cancel: Arc<AtomicBool>,
    cancelling: bool,
    result: mpsc::Receiver<Result<Value, CoreError>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl DependencyInstall {
    fn start(
        engine: Engine,
        feature: &'static str,
        title: &'static str,
        waker: Option<Waker>,
    ) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        let (sender, result) = mpsc::channel();
        let flag = cancel.clone();
        // A failed spawn drops the sender. try_result then reports the failure.
        let worker = thread::Builder::new()
            .name(format!("cliptit-install-{feature}"))
            .spawn(move || {
                let _ = sender.send(engine.install_dependencies_cancellable(feature, &flag));
                if let Some(wake) = waker {
                    wake();
                }
            })
            .ok();
        Self {
            feature,
            title,
            cancel,
            cancelling: false,
            result,
            worker,
        }
    }
    fn request_cancel(&mut self) {
        self.cancelling = true;
        self.cancel.store(true, Ordering::Release);
    }
    fn try_result(&self) -> Option<Result<Value, CoreError>> {
        match self.result.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(CoreError::new(
                ErrorCode::Io,
                "The dependency installation stopped before it returned a report",
            ))),
        }
    }
}

impl Drop for DependencyInstall {
    fn drop(&mut self) {
        // The core installer polls this flag and kills its active process group.
        self.cancel.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[derive(Clone, PartialEq)]
enum SetupNotice {
    Complete(String),
    Incomplete(String),
    Cancelled(String),
}

struct State {
    engine: Engine,
    snapshot: Snapshot,
    server: Option<ApiServer>,
    settings_path: PathBuf,
    saved_settings: cliptit_core::Settings,
    player: Option<Player>,
    preview: player::Preview,
    edit: editor::Workspace,
    program: edit_player::EditPlayer,
    waker: Option<Waker>,
    search: TextEdit,
    results: Vec<Value>,
    search_page: sources::SearchPager,
    source_filter: &'static str,
    source_table: source_table::SourceTable,
    timeline_index: timeline::TimelineIndex,
    thumbnails: timeline::ThumbnailStrip,
    dialog: Option<Dialog>,
    input: TextEdit,
    export_path: TextEdit,
    model_path: TextEdit,
    allow_model_download: bool,
    setup_report: Option<Value>,
    setup_check: Option<SetupCheck>,
    dependency_install: Option<DependencyInstall>,
    setup_notice: Option<SetupNotice>,
    install_details: Option<Value>,
    import_action: &'static str,
    asr_model: &'static str,
    /// ASR choice for Prepare stream. "auto" uses the saved or best local model.
    prepare_asr: &'static str,
    /// The user reviewed the listed downloads and licenses and agreed.
    prepare_consent: bool,
    error: Option<String>,
    notice: String,
    last_follow_key: String,
    last_project_generation: u64,
    source_details: bool,
    /// The marker the marker editor creates or changes.
    marker_draft: Option<markers::MarkerDraft>,
    marker_text: TextEdit,
    /// Held arrow and J/L shuttle state for timeline shortcuts.
    keys: transport_keys::TransportKeys,
    /// The timeline received its startup focus.
    timeline_focused_once: bool,
    confirm: Option<Confirm>,
    /// The user chose to quit without saving. Do not keep recovery data.
    discard_on_quit: bool,
}

impl State {
    fn from_boot(boot: Boot) -> Self {
        let snapshot = boot.engine.snapshot();
        let source_table = source_table::SourceTable::new(&snapshot);
        let timeline_index = timeline::TimelineIndex::new(&snapshot);
        let thumbnails = timeline::ThumbnailStrip::new(&snapshot);
        let mut error = boot.startup_error;
        let recoverable = match boot.engine.recovery_entries() {
            Ok(entries) => entries
                .into_iter()
                .filter(|entry| !entry.owner_active)
                .collect(),
            Err(failure) => {
                error = Some(format!("Recovery snapshots cannot be listed: {failure}"));
                Vec::new()
            }
        };
        Self {
            saved_settings: snapshot.settings.clone(),
            last_project_generation: snapshot.project_generation,
            engine: boot.engine,
            snapshot,
            server: boot.server,
            settings_path: boot.settings_path,
            player: None,
            preview: player::Preview::default(),
            edit: editor::Workspace::default(),
            program: edit_player::EditPlayer::default(),
            waker: None,
            search: TextEdit::new(""),
            results: Vec::new(),
            search_page: sources::SearchPager::default(),
            source_filter: "all",
            source_table,
            timeline_index,
            thumbnails,
            dialog: None,
            input: TextEdit::new(""),
            export_path: TextEdit::new(""),
            model_path: TextEdit::new(""),
            allow_model_download: false,
            setup_report: None,
            setup_check: None,
            dependency_install: None,
            setup_notice: None,
            install_details: None,
            import_action: "Prepare stream",
            asr_model: "cohere-transcribe-2.0-nano",
            prepare_asr: "auto",
            prepare_consent: false,
            error,
            notice: "SOURCE WORKSPACE / All times are source-relative".into(),
            last_follow_key: String::new(),
            source_details: false,
            marker_draft: None,
            marker_text: TextEdit::new(""),
            keys: transport_keys::TransportKeys::default(),
            timeline_focused_once: false,
            confirm: (!recoverable.is_empty()).then_some(Confirm::Recover(recoverable)),
            discard_on_quit: false,
        }
    }
    fn dispatch(&mut self, command: Value) {
        self.try_dispatch(command);
    }
    /// Run a core command and report success. A refused project replacement
    /// opens a confirmation instead of an error.
    fn try_dispatch(&mut self, command: Value) -> bool {
        match self.engine.execute_json(command.clone()) {
            Ok(_) => {
                self.refresh();
                self.error = None;
                true
            }
            Err(error) => {
                if let Some((unsaved, active_jobs)) = unsaved_work(&error) {
                    self.confirm = Some(Confirm::Replace {
                        command,
                        unsaved,
                        active_jobs,
                    });
                    self.error = None;
                } else {
                    self.error = Some(error.to_string());
                }
                false
            }
        }
    }
    /// Work that quitting would lose, read from the core instead of a stale frame.
    fn unsaved_work(&self) -> Option<(bool, u64)> {
        let status = self.engine.status();
        let active_jobs = status
            .jobs
            .iter()
            .filter(|job| {
                matches!(
                    job.status,
                    cliptit_core::JobStatus::Queued | cliptit_core::JobStatus::Running
                )
            })
            .count() as u64;
        (status.dirty || active_jobs > 0).then_some((status.dirty, active_jobs))
    }
    /// Save to the current project path. Return false and explain when it fails.
    fn save_current(&mut self) -> bool {
        if self.snapshot.project_path.is_none() {
            self.open_save_dialog();
            return false;
        }
        self.try_dispatch(json!({"command":"save_project"}))
    }
    fn open_save_dialog(&mut self) {
        self.confirm = None;
        self.import_action = "Save project";
        self.input = TextEdit::new(self.snapshot.project_path.as_deref().unwrap_or(""));
        self.dialog = Some(Dialog::Import);
    }
    fn setup_busy(&self) -> bool {
        self.setup_check.is_some() || self.dependency_install.is_some()
    }
    /// Start the shared core setup check on a worker. A running check or install is reused.
    fn check_setup(&mut self) {
        self.dialog = Some(Dialog::Setup);
        if self.setup_busy() {
            return;
        }
        self.setup_report = None;
        self.setup_notice = None;
        self.install_details = None;
        self.error = None;
        self.setup_check = Some(SetupCheck::start(self.engine.clone(), self.waker.clone()));
    }
    /// Start an explicit dependency installation off the UI thread. Prevents duplicate jobs.
    fn install_dependencies(&mut self, feature: &'static str, title: &'static str) {
        self.dialog = Some(Dialog::Setup);
        if self.setup_busy() {
            return;
        }
        self.setup_notice = None;
        self.install_details = None;
        self.error = None;
        self.dependency_install = Some(DependencyInstall::start(
            self.engine.clone(),
            feature,
            title,
            self.waker.clone(),
        ));
    }
    /// Request cancellation of a running dependency install without blocking the UI thread.
    fn cancel_dependency_install(&mut self) {
        if let Some(install) = &mut self.dependency_install {
            install.request_cancel();
        }
    }
    /// Apply a finished setup check. It never opens or closes a dialog.
    fn poll_setup_check(&mut self) -> bool {
        let Some(result) = self.setup_check.as_ref().and_then(SetupCheck::try_result) else {
            return false;
        };
        self.setup_check = None;
        match result {
            Ok(report) => {
                self.setup_report = Some(report);
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
        true
    }
    /// Apply a finished dependency installation and refresh the setup report.
    /// It never opens or closes a dialog.
    fn poll_dependency_install(&mut self) -> bool {
        let Some(result) = self
            .dependency_install
            .as_ref()
            .and_then(DependencyInstall::try_result)
        else {
            return false;
        };
        let install = self
            .dependency_install
            .take()
            .expect("active dependency install");
        match result {
            Ok(report) => {
                let details = report.get("install").cloned();
                let status = report["install"]["status"].as_str().unwrap_or("complete");
                let has_manual = report["install"]["manual_steps"]
                    .as_array()
                    .is_some_and(|steps| !steps.is_empty());
                let setup_incomplete = report
                    .get("setup_check")
                    .is_some_and(|check| check["status"] != "succeeded");
                let (notice, status_line) = if setup_incomplete {
                    let message = format!(
                        "Installed {}. The setup report is unavailable. Re-check setup.",
                        install.title
                    );
                    (SetupNotice::Incomplete(message.clone()), message)
                } else if status == "incomplete" || has_manual {
                    let message = format!(
                        "{} installation is incomplete. Follow the manual steps below, then re-check setup.",
                        install.title
                    );
                    (SetupNotice::Incomplete(message.clone()), message)
                } else {
                    let message = format!("Installed {}. Setup report refreshed.", install.title);
                    (SetupNotice::Complete(message.clone()), message)
                };
                self.setup_report = if setup_incomplete { None } else { Some(report) };
                self.install_details = details;
                self.setup_notice = Some(notice);
                self.notice = status_line;
                self.error = None;
            }
            Err(error) => {
                self.setup_report = None;
                self.install_details = error.details.clone();
                if error
                    .details
                    .as_ref()
                    .is_some_and(|details| details["status"] == "cancelled")
                {
                    let message = format!("Cancelled {} installation.", install.title);
                    self.setup_notice = Some(SetupNotice::Cancelled(message.clone()));
                    self.notice = message;
                    self.error = None;
                } else {
                    self.setup_notice = None;
                    self.error = Some(error.to_string());
                }
            }
        }
        true
    }
    fn refresh(&mut self) {
        let revision = self.snapshot.project_revision;
        let version = self.snapshot.editor.as_ref().map(|e| e.version);
        self.engine.refresh_snapshot(&mut self.snapshot);
        if version != self.snapshot.editor.as_ref().map(|e| e.version) {
            editor::reconcile(self);
        }
        if self.snapshot.editor.is_some()
            && (revision != self.snapshot.project_revision
                || version.is_none()
                || self.edit.needs_index())
        {
            editor::index_clips(self);
        }
        if self.source_table.sync(&self.snapshot) {
            self.last_follow_key.clear();
        }
        self.timeline_index.sync(&self.snapshot);
        self.thumbnails.reset_if_source_changed(&self.snapshot);
    }
    fn seek(&mut self, position_ms: u64) {
        self.dispatch(json!({"command":"seek", "position_ms":position_ms.min(self.snapshot.project.duration_ms)}));
    }
    /// Restore timeline shortcuts after navigating from a list or a search result.
    fn seek_from_list(position_ms: u64) -> impl Fn(&mut State, &mut Tx) {
        move |s, tx| {
            s.seek(position_ms);
            tx.focus(transport_keys::TIMELINE_FOCUS_KEY, false);
        }
    }
    /// Seek to a saved marker by stable ID via the shared core command layer.
    fn seek_marker(&mut self, marker_id: &str) {
        if let Some(marker) = self
            .snapshot
            .project
            .markers
            .iter()
            .find(|marker| marker.id == marker_id)
        {
            self.seek(marker.start_ms);
        }
    }
    /// Open the editor for a saved marker by stable ID.
    fn edit_marker(&mut self, marker_id: &str, tx: &mut Tx) {
        markers::open_edit(self, marker_id, tx);
    }
    fn toggle_api(&mut self) {
        if self.server.take().is_some() {
            self.notice = "Scripting API stopped for this session".into();
        } else {
            match ApiServer::start(
                self.engine.clone(),
                self.snapshot.settings.scripting_api_port,
            ) {
                Ok(server) => {
                    if let Ok(record) = serde_json::to_string(server.discovery()) {
                        println!("{record}");
                    }
                    self.notice = format!("Scripting API listening on {}", server.discovery().url);
                    self.server = Some(server);
                    self.error = None;
                }
                Err(error) => self.error = Some(error.to_string()),
            }
        }
    }
    fn toggle_follow(&mut self) {
        self.dispatch(
            json!({"command":"set_follow", "enabled":!self.snapshot.settings.follow_playhead}),
        );
        self.last_follow_key.clear();
    }
    fn set_in(&mut self) {
        if self.try_dispatch(json!({"command":"set_in"})) {
            self.notice = "In set. Move to the other end and press O.".into();
        }
    }

    fn mark_range(&mut self) {
        if self.try_dispatch(json!({"command":"set_out"})) {
            self.notice = "Range selected. Press Enter to add the clip or Esc to clear.".into();
        }
    }

    fn clear_range(&mut self) {
        self.dispatch(json!({"command":"clear_selection"}));
        self.notice = "Selection cleared".into();
    }

    fn save_clip(&mut self, tx: &mut Tx) {
        let Some(range) = self.snapshot.selection else {
            return;
        };
        if self.try_dispatch(json!({
            "command":"save_selection",
            "expected_generation":self.snapshot.project_generation,
            "expected_selection":range
        })) {
            if let Some(marker) = self
                .snapshot
                .project
                .markers
                .iter()
                .rev()
                .find(|m| m.start_ms == range.start_ms && m.end_ms == range.end_ms)
            {
                tx.scroll_center_unless_visible_in_instant(
                    "collection-scroll",
                    format!("marker-row-{}", marker.id),
                );
            }
            self.notice = format!(
                "Added clip at {} / {}",
                format_time(range.start_ms),
                format_time(range.end_ms - range.start_ms)
            );
        }
    }

    fn preview_clip(&mut self, start: u64, end: u64, generation: u64) {
        transport_keys::release(self);
        if self.try_dispatch(json!({"command":"play_range","start_ms":start,"end_ms":end,
            "expected_generation":generation}))
        {
            self.keys = transport_keys::TransportKeys::default();
            self.notice = format!("Clip preview / {}", markers::time_text(start, end));
        }
    }
}

fn init() -> State {
    BOOT.with(|boot| State::from_boot(boot.borrow_mut().take().expect("UI boot state")))
}
fn setup(s: &mut State, wake: Waker) {
    s.waker = Some(wake);
}

fn poll(s: &mut State, _: f64, tx: &mut Tx) -> bool {
    let previous_revision = s.snapshot.revision;
    let previous_time = s.snapshot.transport.position_ms;
    let previous_edit = s
        .snapshot
        .editor
        .as_ref()
        .map(|e| (e.position_ms, e.playing));
    s.refresh();
    let mut changed = previous_revision != s.snapshot.revision
        || previous_time != s.snapshot.transport.position_ms;
    changed |= s.poll_setup_check();
    changed |= s.poll_dependency_install();
    if s.last_project_generation != s.snapshot.project_generation {
        s.last_project_generation = s.snapshot.project_generation;
        s.source_details = false;
        s.keys = transport_keys::TransportKeys::default();
        markers::close(s);
        s.last_follow_key.clear();
    }
    let hold_wait = transport_keys::tick(s, std::time::Instant::now());
    if s.snapshot.editor.is_some() {
        if s.snapshot.project.media_path.is_some()
            && s.snapshot
                .editor
                .as_ref()
                .is_some_and(|e| !e.preview_attached)
        {
            editor::command(s, cliptit_core::EditorCommand::AttachPreview);
        }
        changed |= editor::tick_display(s, previous_edit);
        changed |= editor::captions::follow(s, tx);
    }
    if let (Some(editor), Some(sequence)) = (&s.snapshot.editor, &s.snapshot.sequence) {
        let previous = s.program.presentation();
        s.program.set_rate(editor.rate);
        s.program.sync(
            sequence,
            editor.position_ms,
            editor.playing,
            s.snapshot.project.media_path.as_deref(),
            s.snapshot.project_generation,
            s.waker.as_ref(),
        );
        let presentation = s.program.presentation();
        changed |= previous != presentation;
        let wake = std::time::Duration::from_millis(
            if editor.playing
                || presentation.priming
                || s.snapshot.transport.frame_step_pending != 0
            {
                16
            } else {
                100
            },
        );
        tx.wake_after(hold_wait.map_or(wake, |wait| wait.min(wake)));
        if let Some(play_id) = editor.waiting_for_preview
            && s.program.ready_to_start(editor.position_ms)
        {
            changed |= editor::command(s, cliptit_core::EditorCommand::PreviewReady { play_id });
        }
    } else {
        if !s.timeline_focused_once {
            // Start with the timeline selected so transport shortcuts work at once.
            s.timeline_focused_once = true;
            if tx.focused().is_none() && s.dialog.is_none() && s.confirm.is_none() {
                tx.focus(transport_keys::TIMELINE_FOCUS_KEY, false);
            }
        }

        changed |= player::sync(s);
        changed |= s.thumbnails.sync(&s.snapshot, s.waker.as_ref());
        let wake = match s.thumbnails.wake_interval() {
            Some(thumb_wake) => player::wake_interval(s).min(thumb_wake),
            None => player::wake_interval(s),
        };
        tx.wake_after(hold_wait.map_or(wake, |wait| wait.min(wake)));
        changed |= sources::sync_search(s, tx);
        s.timeline_index
            .sync_search(&s.snapshot, &s.search.text, s.source_filter);
    }
    if s.snapshot.settings != s.saved_settings {
        let permanent_changed =
            s.snapshot.settings.scripting_api_enabled != s.saved_settings.scripting_api_enabled;
        match s.snapshot.settings.save(&s.settings_path) {
            Ok(()) => {
                s.saved_settings = s.snapshot.settings.clone();
            }
            Err(error) => s.error = Some(format!("Settings were not saved: {error}")),
        }
        // Apply a settings change once even when the disk write fails.
        s.saved_settings = s.snapshot.settings.clone();
        if permanent_changed && s.snapshot.settings.scripting_api_enabled != s.server.is_some() {
            s.toggle_api();
        }
        changed = true;
    }
    if s.snapshot.editor.is_none()
        && s.snapshot.settings.follow_playhead
        && s.search.text.trim().is_empty()
    {
        let time = s.snapshot.transport.position_ms;
        let active_word = (s.source_filter != "chat")
            .then(|| s.source_table.active_word(time))
            .flatten();
        let row_index = active_word
            .map(|word| word.row_index)
            .or_else(|| s.source_table.follow_index(time, s.source_filter));
        if let Some(row_index) = row_index {
            let row = &s.source_table.rows[row_index];
            let row_key = format!("source-row-{}", row.bucket_ms);
            let word_key = active_word.map(|word| {
                let span = &s.snapshot.project.transcript[word.span_index];
                format!("word-highlight-{}-{}", span.id, word.word_index)
            });
            let key = format!("{row_key}/{word_key:?}");
            if s.last_follow_key != key {
                if let Some(word_key) = word_key {
                    tx.scroll_center_highlight_unless_visible_in_instant(
                        "source-table",
                        row_key,
                        word_key,
                    );
                } else {
                    tx.scroll_center_in_instant("source-table", row_key);
                }
                s.last_follow_key = key;
            }
        } else {
            s.last_follow_key.clear();
        }
    }
    changed
}

fn on_key(s: &mut State, event: &KeyEvent, tx: &mut Tx) -> bool {
    if s.confirm.is_some() {
        // The confirmation owns the keyboard. Escape is the same as Cancel.
        if matches!(event.key, Key::Escape) {
            s.confirm = None;
            return true;
        }
        return false;
    }
    if s.dialog.is_some() {
        return false;
    }
    if s.snapshot.editor.is_some() {
        return editor::on_key(s, event, tx);
    }
    if event.is_command('f') {
        tx.focus("source-search", true);
        return true;
    }
    if event.is_command('o') {
        s.dialog = Some(Dialog::Import);
        return true;
    }
    if event.is_command('s') {
        s.open_save_dialog();
        return true;
    }
    if matches!(event.key, Key::Escape) && tx.focused() == Some("source-search") {
        s.search = TextEdit::new("");
        tx.focus(transport_keys::TIMELINE_FOCUS_KEY, false);
        return true;
    }
    if tx
        .focused()
        .is_some_and(|key| matches!(key, "source-search" | "import-input" | "model-path"))
    {
        return false;
    }
    // Transport and marker shortcuts belong to the focused timeline
    // (`transport_keys`). The window only handles Escape.
    match &event.key {
        Key::Escape => {
            if s.snapshot.pending_in_ms.is_some() || s.snapshot.selection.is_some() {
                s.clear_range();
            }
            s.error = None;
        }
        _ => return false,
    }
    true
}

fn view(s: &State, cx: &mut Cx<State>) -> El {
    cx.foreground(c(INK));
    cx.focus_ring(1.5, 1.5, c(CYAN));
    let (width, height) = cx.window_size();
    let right = (width * 0.185).clamp(240.0, 304.0);
    let left = (width * 0.35).clamp(376.0, 760.0);
    let main_h = (height - 52.0 - timeline::TIMELINE_HEIGHT - 26.0).max(250.0);
    let mut root = if s.snapshot.editor.is_some() {
        editor::view(s, width, height)
    } else {
        col()
        .key("workspace")
        .w_full()
        .h_full()
        .fill(c(BG))
        // A held arrow must not keep playing after the window loses focus.
        .on_window_focus(|s: &mut State, focused, _| {
            if !focused {
                transport_keys::release(s);
            }
        })
        .child(workspace::topbar(s, width))
        .child(
            row()
                .w_full()
                .h(main_h)
                .min_h(0.0)
                .child(sources::panel(s, left, main_h))
                .child(workspace::viewer(s, width - left - right, main_h))
                .child(workspace::inspector(s, right, main_h)),
        )
        .child(transport_keys::wrap(timeline::view(s, width)))
        .child({
            let status_text = s
                .error
                .as_ref()
                .or(s.snapshot.recovery.error.as_ref())
                .unwrap_or(&s.notice);
            row()
                .key("status-bar")
                .w_full()
                .h(26.0)
                .px(14.0)
                .gap(12.0)
                .center_y()
                .justify_between()
                .fill(c(PANEL))
                .border_sides([1.0, 0.0, 0.0, 0.0], c(LINE))
                .child(
                    label(
                        status_text,
                        10.0,
                        if s.error.is_some() || s.snapshot.recovery.error.is_some() {
                            "#f09b95"
                        } else {
                            MUTED
                        },
                    )
                    .key("status-bar-text")
                    .help_when_truncated(status_text.clone())
                    .truncate()
                    .grow(1.0)
                    .min_w(0.0),
                )
                .child(
                    mono(
                        "SPACE/K play   J/L shuttle   Arrows step   M bookmark   I/O select   Enter add clip   +/- zoom",
                        9.0,
                        MUTED,
                    )
                    .truncate(),
                )
        })
    };
    if let Some(dialog) = s.dialog {
        root = root.child(dialogs::view(s, dialog, width, height));
    }
    if let Some(confirm) = &s.confirm {
        root = root.child(dialogs::confirm(s, confirm, width, height));
    }
    root
}

/// Native close button, Alt+F4, and Cmd+W. Rune keeps the window open on Defer.
fn on_close_request(s: &mut State, _: &mut Tx) -> CloseResponse {
    match s.unsaved_work() {
        Some((unsaved, active_jobs)) => {
            s.dialog = None;
            s.confirm = Some(Confirm::Quit {
                unsaved,
                active_jobs,
            });
            CloseResponse::Defer
        }
        None => CloseResponse::Close,
    }
}

/// macOS Cmd+Q, Dock Quit, logout, restart, and shutdown.
fn on_quit_request(s: &mut State, reason: QuitReason, _: &mut Tx) -> QuitResponse {
    if reason == QuitReason::SessionEnd {
        // Do not block a system shutdown. Keep unsaved work as recovery data.
        if let Err(error) = s.engine.flush_recovery() {
            eprintln!("{error}");
        }
        return QuitResponse::Quit;
    }
    match s.unsaved_work() {
        Some((unsaved, active_jobs)) => {
            s.dialog = None;
            s.confirm = Some(Confirm::Quit {
                unsaved,
                active_jobs,
            });
            QuitResponse::Defer
        }
        None => QuitResponse::Quit,
    }
}

/// Runs for every quit path, including ones that bypass the request hooks.
fn on_quit(s: &mut State, _: &mut Tx) {
    // Cancel and join running setup workers so their helper groups stop with the app.
    s.setup_check = None;
    s.dependency_install = None;
    s.thumbnails.shutdown();
    let result = if s.discard_on_quit {
        s.engine.discard_session_recovery()
    } else {
        s.engine.flush_recovery()
    };
    if let Err(error) = result {
        eprintln!("{error}");
    }
}

pub fn run(
    engine: Engine,
    server: Option<ApiServer>,
    settings_path: PathBuf,
    startup_error: Option<String>,
) {
    BOOT.with(|boot| {
        *boot.borrow_mut() = Some(Boot {
            engine,
            server,
            settings_path,
            startup_error,
        })
    });
    rune::App::new(AppSpec {
        min_size: Some((1120.0, 760.0)),
        fonts: &[FONT],
        families: ("IBM Plex Sans", "Menlo"),
        setup: Some(setup),
        poll: Some(poll),
        on_key: Some(on_key),
        ..AppSpec::new("CliptIt Studio", (1480.0, 940.0), init, view)
    })
    .on_close_request(on_close_request)
    .on_quit_request_with_reason(on_quit_request)
    .on_quit(on_quit)
    .run();
}

#[cfg(test)]
mod tests {
    use super::*;
    use cliptit_core::{ChatMessage, Project, SearchSource, TranscriptSpan, Word};
    use rune::{Env, Mods, Runtime};
    use std::time::Duration;

    fn runtime(width: f32, height: f32) -> Runtime<State> {
        runtime_with(Engine::demo(), width, height)
    }
    fn runtime_with(engine: Engine, width: f32, height: f32) -> Runtime<State> {
        let state = State::from_boot(Boot {
            engine,
            server: None,
            settings_path: std::env::temp_dir()
                .join(format!("cliptit-ui-test-{}.json", std::process::id())),
            startup_error: None,
        });
        let mut runtime = Runtime::new(state, view, (width, height), Env::new(true, 1.0));
        runtime.poll = Some(poll);
        runtime.on_key = Some(on_key);
        runtime.frame(0.0);
        runtime
    }
    fn click(runtime: &mut Runtime<State>, key: &str) {
        let (x, y) = runtime
            .find(key)
            .unwrap_or_else(|| panic!("Missing element {key}"));
        runtime.pointer_down(x, y);
        runtime.pointer_up(x, y);
        runtime.frame(0.016);
    }
    fn settle(runtime: &mut Runtime<State>) {
        for _ in 0..12 {
            runtime.frame(0.016);
        }
    }
    fn rect(runtime: &Runtime<State>, key: &str) -> [f32; 4] {
        runtime
            .presented(key)
            .unwrap_or_else(|| panic!("Missing presented element {key}"))
            .0
    }
    fn element_text(runtime: &Runtime<State>, key: &str) -> String {
        runtime
            .elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some(key))
            .and_then(|element| element.text)
            .unwrap_or_else(|| panic!("Missing text element {key}"))
    }
    fn test_project(id: &str, duration_ms: u64) -> Project {
        Project {
            id: id.into(),
            title: format!("Source test {id}"),
            duration_ms,
            ..Project::default()
        }
    }
    fn chat(id: &str, time_ms: u64, text: &str) -> ChatMessage {
        ChatMessage {
            id: id.into(),
            author: "account-name".into(),
            author_id: Some("stable-author".into()),
            author_name: Some("Display Name".into()),
            text: text.into(),
            time_ms,
        }
    }
    /// Prepare stream stops at a one-time setup list. Download stays disabled
    /// until the user agrees. No helper job runs and nothing downloads.
    #[cfg(unix)]
    #[test]
    fn prepare_stream_lists_missing_models_and_requires_explicit_consent() {
        let dir = TempDir::new("prepare-setup");
        std::fs::write(
            dir.0.join("helper.py"),
            "import json,sys\nif sys.argv[1]!='doctor': open(sys.argv[0]+'.ran','w').write('job'); sys.exit(3)\nready={'ready':True,'missing':[]}\nprint(json.dumps({'format_version':1,'python':{'version':'3.12.0'},'features':{k:ready for k in ['local_media','waveform','vod_download','replay_chat','native_transcription','yamnet']}}))\n",
        )
        .unwrap();
        let engine = Engine::new(Project::default())
            .with_helper_config(cliptit_core::HelperConfig {
                script_path: dir.0.join("helper.py"),
                work_dir: dir.0.join("jobs"),
                ..cliptit_core::HelperConfig::default()
            })
            .with_model_config(cliptit_core::ModelConfig {
                app_dir: Some(dir.0.join("app")),
                extra_roots: vec![dir.0.join("models")],
                skip_shared_roots: true,
            });
        let mut rt = runtime_with(engine, 1280.0, 900.0);
        let settled = |rt: &mut Runtime<State>| {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                rt.frame(0.016);
                let preparation = rt.state.snapshot.preparations.last().cloned().unwrap();
                if preparation.status.finished() {
                    return preparation;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "preparation did not settle"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let listed = |preparation: &cliptit_core::Preparation| -> Vec<String> {
            preparation.setup.as_ref().unwrap()["model_downloads"]
                .as_array()
                .unwrap()
                .iter()
                .map(|model| model["id"].as_str().unwrap().to_string())
                .collect()
        };
        click(&mut rt, "import");
        assert_eq!(rt.state.import_action, "Prepare stream");
        rt.update(|s, _| s.input = TextEdit::new("https://www.twitch.tv/videos/2955073909"));
        click(&mut rt, "run-import");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while rt.find("prepare-setup").is_none() {
            assert!(std::time::Instant::now() < deadline, "no setup list");
            std::thread::sleep(Duration::from_millis(20));
            rt.frame(0.016);
        }
        let setup = rt
            .state
            .snapshot
            .preparations
            .last()
            .unwrap()
            .setup
            .clone()
            .unwrap();
        assert_eq!(
            setup["model_downloads"][0]["id"],
            "cohere-transcribe-2.0-nano"
        );
        assert_eq!(setup["model_downloads"][1]["id"], "yamnet-1");
        assert!(element_disabled(&rt, "prepare-download"));
        click(&mut rt, "prepare-consent");
        assert!(rt.state.prepare_consent);
        assert!(!element_disabled(&rt, "prepare-download"));
        // Choosing another model withdraws the consent and plans again, so
        // the visible list is the list for the visible model.
        click(&mut rt, "prepare-model-parakeet-tdt-0.6b-v3");
        assert!(!rt.state.prepare_consent);
        let replanned = settled(&mut rt);
        assert_eq!(
            replanned.options.asr_model.as_deref(),
            Some("parakeet-tdt-0.6b-v3")
        );
        let visible = listed(&replanned);
        assert_eq!(visible, ["parakeet-tdt-0.6b-v3", "yamnet-1"]);
        assert!(element_text(&rt, "prepare-plan-model").contains("parakeet-tdt-0.6b-v3"));
        assert!(element_disabled(&rt, "prepare-download"));
        assert!(rt.find("prepare-stage-Transcript").is_some());
        assert!(!dir.0.join("helper.py.ran").exists());
        assert!(rt.state.snapshot.jobs.is_empty());
        // Make the listed models local so the retry needs no network, then
        // agree and continue. The run must use the visible family, and the
        // consent must cover exactly the visible list.
        local_models(&dir.0.join("models"));
        click(&mut rt, "prepare-consent");
        assert!(!element_disabled(&rt, "prepare-download"));
        click(&mut rt, "prepare-download");
        assert!(!rt.state.prepare_consent);
        let retried = settled(&mut rt);
        assert_eq!(
            retried.options.asr_model.as_deref(),
            Some("parakeet-tdt-0.6b-v3")
        );
        assert_eq!(retried.approved_downloads.as_ref(), Some(&visible));
        assert_eq!(retried.models["asr"]["family"], "parakeet");
        assert_eq!(retried.models["asr"]["model_id"], "parakeet-tdt-0.6b-v3");
        assert!(retried.download.is_none());
    }

    /// Sparse local copies of the Parakeet GGUF and a YAMNet directory.
    fn local_models(root: &std::path::Path) {
        std::fs::create_dir_all(root.join("yamnet/variables")).unwrap();
        std::fs::create_dir_all(root.join("yamnet/assets")).unwrap();
        std::fs::write(root.join("yamnet/saved_model.pb"), b"graph").unwrap();
        std::fs::write(root.join("yamnet/variables/variables.index"), b"index").unwrap();
        let mut classes = String::from("index,mid,display_name\n");
        for index in 0..521 {
            classes.push_str(&format!("{index},/m/{index},Class {index}\n"));
        }
        std::fs::write(root.join("yamnet/assets/yamnet_class_map.csv"), classes).unwrap();
        let path = root.join("parakeet-tdt-0.6b-v3-Q8_0.gguf");
        let mut data = b"GGUF".to_vec();
        data.extend(3_u32.to_le_bytes());
        data.extend(0_u64.to_le_bytes());
        data.extend(2_u64.to_le_bytes());
        for (key, value) in [
            ("general.architecture", "parakeet"),
            ("stt.variant", "tdt-0.6b-v3"),
        ] {
            data.extend((key.len() as u64).to_le_bytes());
            data.extend(key.as_bytes());
            data.extend(8_u32.to_le_bytes());
            data.extend((value.len() as u64).to_le_bytes());
            data.extend(value.as_bytes());
        }
        std::fs::write(&path, &data).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(739_508_576)
            .unwrap();
    }

    #[test]
    fn inference_download_consent_defaults_off_and_resets_on_action_or_model_change() {
        let mut rt = runtime(1120.0, 760.0);
        click(&mut rt, "import");
        click(&mut rt, "action-Transcribe");
        // The dialog opens on the taller Prepare stream panel. Let it resize.
        settle(&mut rt);
        let dialog = rect(&rt, "dialog");
        assert!(
            dialog[1] >= 0.0 && dialog[1] + dialog[3] <= 760.0,
            "dialog must fit the window: {dialog:?}"
        );
        assert!(!rt.state.allow_model_download);
        click(&mut rt, "allow-model-download");
        assert!(rt.state.allow_model_download);
        click(&mut rt, "model-parakeet-tdt-0.6b-v3");
        assert!(!rt.state.allow_model_download);
        click(&mut rt, "allow-model-download");
        assert!(rt.state.allow_model_download);
        click(&mut rt, "action-Audio classes");
        assert!(!rt.state.allow_model_download);
        assert!(rt.find("allow-model-download").is_some());
    }

    #[test]
    fn timeline_scrub_and_api_seek_share_the_playhead() {
        let mut rt = runtime(1480.0, 940.0);
        click(&mut rt, "timeline-waveform");
        let expected = rt.state.snapshot.project.duration_ms / 2;
        assert!(
            rt.state
                .engine
                .snapshot()
                .transport
                .position_ms
                .abs_diff(expected)
                < 1_000
        );
        rt.state
            .engine
            .execute_json(json!({"command":"seek","position_ms":123_456}))
            .unwrap();
        rt.frame(0.016);
        assert_eq!(rt.state.snapshot.transport.position_ms, 123_456);
    }
    #[test]
    fn text_search_results_seek_and_markers_use_core_commands() {
        let mut rt = runtime(1480.0, 940.0);
        let word = rt.state.snapshot.project.transcript[0].words[0]
            .text
            .clone();
        rt.state.search = TextEdit::new(&word);
        rt.frame(0.016);
        assert!(!rt.state.results.is_empty());
        let expected = rt.state.results[0]["time_ms"].as_u64().unwrap();
        click(&mut rt, "result-0");
        assert_eq!(rt.state.snapshot.transport.position_ms, expected);
        let before = rt.state.snapshot.project.markers.len();
        click(&mut rt, "add-marker");
        assert!(rt.state.dialog == Some(Dialog::Marker));
        click(&mut rt, "marker-save");
        assert!(rt.state.dialog.is_none());
        let markers = rt.state.engine.snapshot().project.markers;
        assert_eq!(markers.len(), before + 1);
        let added = markers.last().unwrap();
        assert!(added.is_point());
        assert_eq!(added.start_ms, expected);
        assert_eq!(added.label, "");
        assert_eq!(added.color, None);
    }
    fn press(rt: &mut Runtime<State>, key: Key) {
        rt.key(KeyEvent {
            key,
            mods: Mods::default(),
        });
        rt.frame(0.016);
    }
    fn release_key(rt: &mut Runtime<State>, key: Key) {
        rt.key_up(KeyEvent {
            key,
            mods: Mods::default(),
        });
        rt.frame(0.016);
    }
    fn focus(rt: &mut Runtime<State>, key: &'static str) {
        rt.update(move |_, tx| tx.focus(key, false));
        rt.frame(0.016);
    }
    fn transport(rt: &Runtime<State>) -> cliptit_core::Transport {
        rt.state.engine.snapshot().transport
    }

    #[test]
    fn timeline_owns_transport_shortcuts_and_text_fields_keep_keys() {
        let mut rt = runtime(1480.0, 940.0);
        // Startup selects the timeline.
        rt.update(|_, tx| assert_ne!(tx.focused(), Some("source-search")));
        press(&mut rt, Key::Text(" ".into()));
        assert!(transport(&rt).playing);
        press(&mut rt, Key::Text("k".into()));
        assert!(!transport(&rt).playing);
        // A text field keeps Space and letters.
        focus(&mut rt, "source-search");
        press(&mut rt, Key::Text(" ".into()));
        press(&mut rt, Key::Text("l".into()));
        press(&mut rt, Key::Text("m".into()));
        assert!(!transport(&rt).playing);
        assert!(rt.state.dialog.is_none());
        // Nothing focused: no transport shortcut either.
        rt.update(|_, tx| tx.blur());
        rt.frame(0.016);
        press(&mut rt, Key::Text(" ".into()));
        assert!(!transport(&rt).playing);
        // Clicking the timeline selects it again.
        let (x, y) = rt.find(transport_keys::TIMELINE_FOCUS_KEY).unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.016);
        rt.update(|_, tx| assert_ne!(tx.focused(), Some("source-search")));
        press(&mut rt, Key::Text(" ".into()));
        assert!(transport(&rt).playing);
    }

    #[test]
    fn arrow_taps_step_frames_and_holds_play_at_half_speed() {
        let mut rt = runtime(1480.0, 940.0);
        rt.state.seek(10_000);
        rt.frame(0.016);
        // Default 30 fps until the decoder reports a rate.
        press(&mut rt, Key::Right);
        assert_eq!(transport(&rt).position_ms, 10_034);
        release_key(&mut rt, Key::Right);
        assert!(!rt.state.keys.hold_active());
        press(&mut rt, Key::Left);
        assert_eq!(transport(&rt).position_ms, 10_000);
        release_key(&mut rt, Key::Left);
        rt.state
            .dispatch(json!({"command":"set_frame_rate","frame_rate":25.0}));
        press(&mut rt, Key::Left);
        assert_eq!(transport(&rt).position_ms, 9_960);

        // Holding Left turns into reverse half-speed playback.
        let pressed = std::time::Instant::now();
        rt.state.keys = transport_keys::TransportKeys::default();
        transport_keys::press_arrow(&mut rt.state, -1, pressed);
        assert!(transport_keys::tick(&mut rt.state, pressed).is_some());
        assert!(!transport(&rt).playing);
        transport_keys::tick(&mut rt.state, pressed + transport_keys::HOLD_DELAY);
        let held = transport(&rt);
        assert!(held.playing);
        assert_eq!(held.rate, -0.5);
        release_key(&mut rt, Key::Left);
        let released = transport(&rt);
        assert!(!released.playing);
        assert_eq!(released.rate, 1.0);

        // Window deactivation ends a held press.
        let pressed = std::time::Instant::now();
        transport_keys::press_arrow(&mut rt.state, 1, pressed);
        transport_keys::tick(&mut rt.state, pressed + transport_keys::HOLD_DELAY);
        assert!(transport(&rt).playing);
        rt.window_focus(false);
        rt.frame(0.016);
        assert!(!rt.state.keys.hold_active());
        assert!(!transport(&rt).playing);
        rt.window_focus(true);
        rt.frame(0.016);

        // Focus loss ends a held Right press too.
        let pressed = std::time::Instant::now();
        transport_keys::press_arrow(&mut rt.state, 1, pressed);
        transport_keys::tick(&mut rt.state, pressed + transport_keys::HOLD_DELAY);
        assert_eq!(transport(&rt).rate, 0.5);
        assert!(transport(&rt).playing);
        focus(&mut rt, "source-search");
        assert!(!rt.state.keys.hold_active());
        assert!(!transport(&rt).playing);
        assert_eq!(transport(&rt).rate, 1.0);
    }

    #[test]
    fn toggling_play_during_arrow_holds_pauses_in_both_directions() {
        let mut rt = runtime(1480.0, 940.0);
        for direction in [-1, 1] {
            for key in [" ", "k"] {
                rt.state.seek(10_000);
                let pressed = std::time::Instant::now();
                transport_keys::press_arrow(&mut rt.state, direction, pressed);
                transport_keys::tick(&mut rt.state, pressed + transport_keys::HOLD_DELAY);
                assert!(transport(&rt).playing);
                press(&mut rt, Key::Text(key.into()));
                assert!(!transport(&rt).playing, "{key:?} must pause a held arrow");
                assert!(!rt.state.keys.hold_active());
                assert_eq!(transport(&rt).rate, 1.0);
            }
        }
    }

    #[test]
    fn j_k_l_shuttle_cycles_speeds_and_restores_the_rate() {
        let mut rt = runtime(1480.0, 940.0);
        rt.state.seek(60_000);
        rt.state.dispatch(json!({"command":"set_rate","rate":1.5}));
        rt.frame(0.016);
        let mut rates = Vec::new();
        for _ in 0..5 {
            press(&mut rt, Key::Text("l".into()));
            rates.push(transport(&rt).rate);
        }
        assert_eq!(rates, [1.0, 2.0, 4.0, 8.0, 1.0]);
        assert!(transport(&rt).playing);
        press(&mut rt, Key::Text("j".into()));
        assert_eq!(transport(&rt).rate, -1.0);
        press(&mut rt, Key::Text("J".into()));
        assert_eq!(transport(&rt).rate, -2.0);
        assert!(transport(&rt).playing);
        press(&mut rt, Key::Text("k".into()));
        assert!(!transport(&rt).playing);
        assert_eq!(transport(&rt).rate, 1.5);
        // Space after a reverse shuttle plays forward.
        press(&mut rt, Key::Text("j".into()));
        press(&mut rt, Key::Text(" ".into()));
        assert!(!transport(&rt).playing);
        press(&mut rt, Key::Text(" ".into()));
        assert!(transport(&rt).playing);
        assert_eq!(transport(&rt).rate, 1.5);
    }

    #[test]
    fn reverse_playback_runs_on_the_core_clock_with_media_attached() {
        let mut rt = runtime(1120.0, 760.0);
        let path = std::env::temp_dir().join(format!(
            "cliptit-ui-reverse-{}-{}.media",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        std::fs::write(&path, b"not real media").unwrap();
        let mut project = test_project("reverse", 60_000);
        project.media_path = Some(path.to_string_lossy().into_owned());
        rt.state
            .dispatch(json!({"command":"import_project","project":project,"discard_unsaved":true}));
        rt.frame(0.016);
        assert!(transport(&rt).external_clock);
        rt.state.seek(30_000);
        rt.state.dispatch(json!({"command":"set_rate","rate":-1.0}));
        rt.state.dispatch(json!({"command":"play"}));
        rt.frame(0.016);
        assert!(!transport(&rt).external_clock);
        std::thread::sleep(Duration::from_millis(40));
        rt.frame(0.016);
        assert!(transport(&rt).position_ms < 30_000);
        rt.state.dispatch(json!({"command":"pause"}));
        rt.state.dispatch(json!({"command":"set_rate","rate":1.0}));
        rt.frame(0.016);
        assert!(transport(&rt).external_clock);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn m_opens_the_marker_editor_and_enter_saves_text_and_color() {
        let mut rt = runtime(1480.0, 940.0);
        rt.state.seek(42_123);
        rt.frame(0.016);
        let before = rt.state.engine.snapshot().project.markers.len();
        press(&mut rt, Key::Text("m".into()));
        assert!(rt.state.dialog == Some(Dialog::Marker));
        rt.update(|_, tx| assert_eq!(tx.focused(), Some(markers::MARKER_INPUT_KEY)));
        // Typing into the editor never reaches the timeline.
        press(&mut rt, Key::Text(" ".into()));
        assert!(!transport(&rt).playing);
        rt.state.marker_text = TextEdit::new("  Big laugh  ");
        click(&mut rt, "marker-color-4");
        focus(&mut rt, markers::MARKER_INPUT_KEY);
        press(&mut rt, Key::Enter);
        assert!(rt.state.dialog.is_none());
        let markers = rt.state.engine.snapshot().project.markers;
        assert_eq!(markers.len(), before + 1);
        let added = markers.last().unwrap().clone();
        assert_eq!((added.start_ms, added.end_ms), (42_123, 42_123));
        assert_eq!(added.label, "Big laugh");
        assert_eq!(added.color.as_deref(), Some("#71DED5"));

        // The inspector edits text and color, then deletes.
        rt.frame(0.016);
        click(&mut rt, &format!("edit-marker-{}", added.id));
        assert!(rt.state.dialog == Some(Dialog::Marker));
        assert_eq!(rt.state.marker_text.text, "Big laugh");
        rt.state.marker_text = TextEdit::new("");
        click(&mut rt, "marker-color-0");
        click(&mut rt, "marker-save");
        let edited = rt
            .state
            .engine
            .snapshot()
            .project
            .markers
            .into_iter()
            .find(|marker| marker.id == added.id)
            .unwrap();
        assert_eq!(edited.label, "");
        assert_eq!(edited.color, None);
        assert_eq!((edited.start_ms, edited.end_ms), (42_123, 42_123));
        click(&mut rt, &format!("edit-marker-{}", added.id));
        click(&mut rt, "marker-delete");
        assert_eq!(rt.state.engine.snapshot().project.markers.len(), before);

        // Escape cancels without a marker, and I then M opens a range.
        focus(&mut rt, transport_keys::TIMELINE_FOCUS_KEY);
        press(&mut rt, Key::Text("m".into()));
        press(&mut rt, Key::Escape);
        assert!(rt.state.dialog.is_none());
        assert_eq!(rt.state.engine.snapshot().project.markers.len(), before);
        focus(&mut rt, transport_keys::TIMELINE_FOCUS_KEY);
        press(&mut rt, Key::Text("i".into()));
        rt.state.seek(45_000);
        rt.frame(0.016);
        press(&mut rt, Key::Text("m".into()));
        let draft = rt.state.marker_draft.clone().unwrap();
        assert_eq!((draft.start_ms, draft.end_ms), (42_123, 45_000));
        click(&mut rt, "marker-save");
        let range = rt
            .state
            .engine
            .snapshot()
            .project
            .markers
            .last()
            .unwrap()
            .clone();
        assert_eq!((range.start_ms, range.end_ms), (42_123, 45_000));
    }

    #[test]
    fn marker_editor_preserves_legacy_text_when_only_color_changes() {
        for label in ["a\nb".to_owned(), "x".repeat(501)] {
            let mut project = Engine::demo().snapshot().project;
            project.markers[0].label = label.clone();
            let marker_id = project.markers[0].id.clone();
            let mut rt = runtime_with(Engine::new(project), 1480.0, 940.0);
            rt.update(move |state, tx| markers::open_edit(state, &marker_id, tx));
            rt.frame(0.016);
            click(&mut rt, "marker-color-1");
            click(&mut rt, "marker-save");
            let marker = &rt.state.engine.snapshot().project.markers[0];
            assert_eq!(marker.label, label);
            assert_eq!(marker.color.as_deref(), Some("#F07167"));
            assert!(rt.state.dialog.is_none());
        }
    }

    #[test]
    fn marker_drafts_cannot_save_or_delete_after_a_same_id_project_reload() {
        for delete in [false, true] {
            let mut rt = runtime(1480.0, 940.0);
            let marker_id = rt.state.snapshot.project.markers[0].id.clone();
            rt.update(move |state, tx| markers::open_edit(state, &marker_id, tx));
            rt.frame(0.016);
            rt.state.marker_text = TextEdit::new("Stale draft");
            let reloaded = rt.state.engine.snapshot().project;
            // Replace through the API without giving the UI another poll first.
            rt.state
                .engine
                .execute_json(
                    json!({"command":"import_project","project":reloaded,"discard_unsaved":true}),
                )
                .unwrap();
            if delete {
                click(&mut rt, "marker-delete");
            } else {
                markers::commit(&mut rt.state);
            }
            assert_eq!(rt.state.engine.snapshot().project, reloaded);
            rt.frame(0.016);
            assert!(rt.state.marker_draft.is_none());
            assert!(rt.state.dialog != Some(Dialog::Marker));
        }
    }

    #[test]
    fn dialogs_block_background_shortcuts_and_dismiss() {
        let mut rt = runtime(1120.0, 760.0);
        click(&mut rt, "import");
        assert!(rt.state.dialog == Some(Dialog::Import));
        rt.key(KeyEvent {
            key: Key::Text("m".into()),
            mods: Mods::default(),
        });
        rt.frame(0.016);
        assert!(!rt.state.engine.snapshot().transport.playing);
        click(&mut rt, "close-dialog");
        assert!(rt.state.dialog.is_none());
    }

    #[test]
    fn source_table_aligns_columns_and_seeks_exact_source_times() {
        let mut rt = runtime(1480.0, 940.0);
        let mut project = test_project("aligned", 3_600_000);
        project.transcript = vec![
            TranscriptSpan {
                id: "timed".into(),
                start_ms: 10_100,
                end_ms: 11_000,
                text: "exact word".into(),
                words: vec![
                    Word {
                        text: "exact".into(),
                        start_ms: 10_125,
                        end_ms: 10_250,
                    },
                    Word {
                        text: "word".into(),
                        start_ms: 10_400,
                        end_ms: 10_500,
                    },
                ],
            },
            TranscriptSpan {
                id: "fallback".into(),
                start_ms: 200_000,
                end_ms: 201_000,
                text: "Segment-only fallback keeps this full passage.".into(),
                words: Vec::new(),
            },
        ];
        project.chat = vec![chat("aligned-chat", 10_400, "Aligned chat")];
        rt.state
            .dispatch(json!({"command":"import_project","project":project}));
        settle(&mut rt);

        assert_eq!(rt.state.source_table.rows.len(), 2);
        let panel_width = rect(&rt, "source-panel")[2];
        assert!((0.34..=0.36).contains(&(panel_width / 1480.0)));
        let time_header = rect(&rt, "source-time-header");
        let transcript_header = rect(&rt, "source-transcript-header");
        let chat_header = rect(&rt, "source-chat-header");
        assert!(time_header[0] < transcript_header[0]);
        assert!(transcript_header[0] < chat_header[0]);
        let time = rect(&rt, "source-time-10000");
        let transcript = rect(&rt, "source-transcript-10000");
        let chat_rect = rect(&rt, "source-chat-10000");
        assert!(time[0] < transcript[0] && transcript[0] < chat_rect[0]);
        assert!((time[1] - transcript[1]).abs() < 0.5);
        assert!((transcript[1] - chat_rect[1]).abs() < 0.5);
        assert!((transcript[2] - chat_rect[2]).abs() < 1.0);
        assert_eq!(
            element_text(&rt, "chat-text-aligned-chat"),
            "Display Name  Aligned chat"
        );

        click(&mut rt, "word-timed-0");
        assert_eq!(rt.state.snapshot.transport.position_ms, 10_125);
        click(&mut rt, "chat-aligned-chat");
        assert_eq!(rt.state.snapshot.transport.position_ms, 10_400);

        rt.state
            .engine
            .execute_json(json!({"command":"seek","position_ms":200_000}))
            .unwrap();
        settle(&mut rt);
        click(&mut rt, "span-text-fallback");
        assert_eq!(rt.state.snapshot.transport.position_ms, 200_000);
    }

    #[test]
    fn long_span_shares_later_word_rows_with_chat_and_api_seek_follows() {
        let mut rt = runtime(1480.0, 940.0);
        let mut project = test_project("long-aligned", 60_000);
        project.transcript = vec![TranscriptSpan {
            id: "long".into(),
            start_ms: 0,
            end_ms: 30_000,
            text: "thirty seconds".into(),
            words: (0..30)
                .map(|index| Word {
                    text: format!("word-{index}"),
                    start_ms: index * 1_000,
                    end_ms: index * 1_000 + 800,
                })
                .collect(),
        }];
        project.chat = vec![chat("fifteen", 15_400, "Chat at fifteen seconds")];
        rt.state
            .dispatch(json!({"command":"import_project","project":project}));
        settle(&mut rt);
        assert_eq!(rt.state.source_table.rows.len(), 30);
        assert_eq!(
            rt.state
                .source_table
                .rows
                .iter()
                .flat_map(|row| &row.transcript)
                .map(|chunk| chunk.word_end - chunk.word_start)
                .sum::<usize>(),
            30
        );

        let initial_offset = rt.scroll_offset_f64("source-table").unwrap().1;
        rt.state
            .engine
            .execute_json(json!({"command":"seek","position_ms":15_500}))
            .unwrap();
        settle(&mut rt);
        assert!(rt.scroll_offset_f64("source-table").unwrap().1 > initial_offset);
        assert!(rt.find("word-long-15").is_some());
        assert!(rt.find("chat-fifteen").is_some());
        let transcript = rect(&rt, "source-transcript-15000");
        let chat_rect = rect(&rt, "source-chat-15000");
        assert!((transcript[1] - chat_rect[1]).abs() < 0.5);
        click(&mut rt, "word-long-15");
        assert_eq!(rt.state.snapshot.transport.position_ms, 15_000);
        click(&mut rt, "chat-fifteen");
        assert_eq!(rt.state.snapshot.transport.position_ms, 15_400);

        rt.state
            .engine
            .execute_json(json!({"command":"seek","position_ms":29_100}))
            .unwrap();
        settle(&mut rt);
        click(&mut rt, "word-long-29");
        assert_eq!(rt.state.snapshot.transport.position_ms, 29_000);
    }

    #[test]
    fn follow_centers_a_cross_second_word_inside_the_viewport() {
        let mut rt = runtime(1480.0, 940.0);
        let mut project = test_project("cross-second", 20_000);
        project.transcript = vec![TranscriptSpan {
            id: "held".into(),
            start_ms: 9_000,
            end_ms: 12_000,
            text: "held".into(),
            words: vec![Word {
                text: "held".into(),
                start_ms: 9_900,
                end_ms: 11_200,
            }],
        }];
        project.chat = vec![chat("tall-chat", 10_400, &"chat ".repeat(300))];
        rt.state
            .dispatch(json!({"command":"import_project","project":project}));
        settle(&mut rt);
        rt.state
            .engine
            .execute_json(json!({"command":"seek","position_ms":10_500}))
            .unwrap();
        settle(&mut rt);

        assert!(rt.state.last_follow_key.starts_with("source-row-9000/"));
        let viewport = rect(&rt, "source-table");
        let word = rect(&rt, "word-held-0");
        assert!(
            word[1] >= viewport[1] - 0.5 && word[1] + word[3] <= viewport[1] + viewport[3] + 0.5,
            "active word {word:?} must be inside source viewport {viewport:?}"
        );
        click(&mut rt, "word-held-0");
        assert_eq!(rt.state.snapshot.transport.position_ms, 9_900);
    }

    #[test]
    fn long_source_text_grows_naturally_without_losing_content() {
        let mut rt = runtime(1120.0, 760.0);
        let mut project = test_project("long-text", 5_000);
        project.transcript = vec![TranscriptSpan {
            id: "dense".into(),
            start_ms: 0,
            end_ms: 4_000,
            text: vec!["word"; 60].join(" "),
            words: (0..60)
                .map(|index| Word {
                    text: format!("word{index}"),
                    start_ms: index * 10,
                    end_ms: index * 10 + 8,
                })
                .collect(),
        }];
        let long_chat = "xy".repeat(300);
        project.chat = vec![chat("long-chat", 100, &long_chat)];
        rt.state
            .dispatch(json!({"command":"import_project","project":project}));
        settle(&mut rt);

        assert!(rect(&rt, "source-row-0")[3] > 72.0);
        assert!(rect(&rt, "source-words-0-0")[3] > 84.0);
        assert!(rect(&rt, "chat-long-chat")[3] > 72.0);
        assert!(rt.presented("word-dense-59").is_some());
        assert_eq!(
            element_text(&rt, "chat-text-long-chat"),
            format!("Display Name  {long_chat}")
        );
        assert!(rect(&rt, "video-viewer")[2] >= 470.0);
        assert!(rect(&rt, "inspector")[2] >= 200.0);
    }

    #[test]
    fn chat_offset_and_project_replacement_rebuild_source_rows() {
        let mut rt = runtime(1120.0, 760.0);
        let mut project = test_project("offset", 3_600_000);
        project.transcript = vec![TranscriptSpan {
            id: "timed".into(),
            start_ms: 10_100,
            end_ms: 11_000,
            text: "timed".into(),
            words: vec![Word {
                text: "timed".into(),
                start_ms: 10_100,
                end_ms: 10_200,
            }],
        }];
        project.chat = vec![chat("offset-chat", 10_400, "Offset chat")];
        rt.state
            .dispatch(json!({"command":"import_project","project":project}));
        settle(&mut rt);
        assert_eq!(rt.state.source_table.rows.len(), 1);
        let generation = rt.state.source_table.generation;

        rt.state
            .dispatch(json!({"command":"set_chat_delay","delay_ms":-1_500}));
        settle(&mut rt);
        assert!(rt.state.source_table.generation > generation);
        assert_eq!(rt.state.source_table.rows.len(), 2);
        assert_eq!(rt.state.source_table.rows[0].bucket_ms, 8_000);
        click(&mut rt, "chat-offset-chat");
        assert_eq!(rt.state.snapshot.transport.position_ms, 8_900);

        rt.state
            .dispatch(json!({"command":"set_chat_delay","delay_ms":0}));
        let mut replacement = test_project("replacement", 5_000);
        replacement.chat = vec![chat("new-chat", 1_000, "Replacement")];
        rt.state.dispatch(
            json!({"command":"import_project","project":replacement,"discard_unsaved":true}),
        );
        settle(&mut rt);
        assert_eq!(rt.state.source_table.rows.len(), 1);
        assert_eq!(rt.state.source_table.rows[0].bucket_ms, 1_000);
        assert!(rt.find("chat-new-chat").is_some());
        assert!(rt.find("chat-offset-chat").is_none());
    }

    #[test]
    fn manual_source_wheel_pauses_follow_and_resume_restores_it() {
        let mut rt = runtime(1480.0, 940.0);
        let mut project = test_project("follow", 60_000);
        project.transcript = vec![TranscriptSpan {
            id: "long".into(),
            start_ms: 0,
            end_ms: 30_000,
            text: "thirty seconds".into(),
            words: (0..30)
                .map(|index| Word {
                    text: format!("word-{index}"),
                    start_ms: index * 1_000,
                    end_ms: index * 1_000 + 800,
                })
                .collect(),
        }];
        rt.state
            .dispatch(json!({"command":"import_project","project":project}));
        settle(&mut rt);
        let viewport = rect(&rt, "source-table");
        let before = rt.scroll_offset_f64("source-table");
        let x = viewport[0] + viewport[2] * 0.5;
        let y = viewport[1] + viewport[3] * 0.5;
        rt.pointer_move(x, y);
        rt.wheel_event(rune::WheelEvent::new(0.0, -120.0).at(x, y));
        rt.frame(0.016);
        assert!(rt.scroll_offset_f64("source-table").unwrap().1 > before.unwrap().1);
        assert!(!rt.state.snapshot.settings.follow_playhead);
        click(&mut rt, "follow");
        assert!(rt.state.snapshot.settings.follow_playhead);
        rt.state
            .engine
            .execute_json(json!({"command":"seek","position_ms":20_100}))
            .unwrap();
        settle(&mut rt);
        assert!(rt.find("word-long-20").is_some());
    }

    #[test]
    fn source_filters_still_apply_to_shared_search() {
        let mut rt = runtime(1480.0, 940.0);
        rt.state.search = TextEdit::new("duck");
        rt.frame(0.016);
        let all = rt.state.results.len();
        assert!(all > 1);
        assert!(rt.state.results.iter().any(|hit| hit["source"] == "chat"));
        assert!(
            rt.state
                .results
                .iter()
                .any(|hit| hit["source"] == "transcript")
        );
        click(&mut rt, "filter-chat");
        assert!(!rt.state.results.is_empty());
        assert!(rt.state.results.iter().all(|hit| hit["source"] == "chat"));
        click(&mut rt, "filter-transcript");
        assert!(!rt.state.results.is_empty());
        assert!(
            rt.state
                .results
                .iter()
                .all(|hit| hit["source"] == "transcript")
        );
        click(&mut rt, "filter-all");
        assert_eq!(rt.state.results.len(), all);
    }

    fn paged_project(id: &str, chats: u64, spans: u64) -> Project {
        let mut project = test_project(id, 3_600_000);
        project.chat = (0..chats)
            .map(|index| {
                chat(
                    &format!("c{index:04}"),
                    1_000 + index * 1_000,
                    &format!("needle chat {index}"),
                )
            })
            .collect();
        project.transcript = (0..spans)
            .map(|index| {
                let start_ms = 1_500 + index * 1_000;
                TranscriptSpan {
                    id: format!("t{index:04}"),
                    start_ms,
                    end_ms: start_ms + 900,
                    text: "plain needle".into(),
                    words: vec![
                        Word {
                            text: "plain".into(),
                            start_ms,
                            end_ms: start_ms + 200,
                        },
                        Word {
                            text: "needle".into(),
                            start_ms: start_ms + 333,
                            end_ms: start_ms + 600,
                        },
                    ],
                }
            })
            .collect();
        project
    }
    fn element_disabled(runtime: &Runtime<State>, key: &str) -> bool {
        runtime
            .elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some(key))
            .map(|element| element.disabled)
            .unwrap_or_else(|| panic!("Missing element {key}"))
    }
    fn result_ids(runtime: &Runtime<State>) -> Vec<String> {
        runtime
            .state
            .results
            .iter()
            .map(|hit| hit["id"].as_str().unwrap().to_owned())
            .collect()
    }
    fn core_page_ids(runtime: &Runtime<State>, source: SearchSource, offset: usize) -> Vec<String> {
        let page = runtime
            .state
            .engine
            .search("needle", source, sources::SEARCH_PAGE, offset)
            .unwrap();
        page.hits.into_iter().map(|hit| hit.id).collect()
    }

    #[test]
    fn search_pages_reach_last_chat_and_transcript_matches_and_seek_exactly() {
        let mut rt = runtime(1480.0, 940.0);
        rt.state.dispatch(
            json!({"command":"import_project","project":paged_project("paged", 260, 250)}),
        );
        settle(&mut rt);
        rt.state.search = TextEdit::new("needle");
        rt.frame(0.016);
        assert_eq!(rt.state.search_page.total, 510);
        assert_eq!(rt.state.results.len(), 200);
        assert_eq!(element_text(&rt, "search-page-status"), "Page 1 of 3");
        assert!(element_disabled(&rt, "search-prev"));
        assert!(!element_disabled(&rt, "search-next"));

        let list = rect(&rt, "search-results");
        let (x, y) = (list[0] + list[2] * 0.5, list[1] + list[3] * 0.5);
        rt.pointer_move(x, y);
        rt.wheel_event(rune::WheelEvent::new(0.0, -600.0).at(x, y));
        settle(&mut rt);
        assert!(rt.scroll_offset_f64("search-results").unwrap().1 > 0.0);
        click(&mut rt, "search-next");
        settle(&mut rt);
        assert_eq!(rt.scroll_offset_f64("search-results").unwrap().1, 0.0);
        assert_eq!(rt.state.search_page.shown_offset, 200);
        assert_eq!(result_ids(&rt), core_page_ids(&rt, SearchSource::All, 200));
        click(&mut rt, "search-next");
        assert_eq!(rt.state.search_page.shown_offset, 400);
        assert_eq!(rt.state.results.len(), 110);
        assert_eq!(element_text(&rt, "search-page-status"), "Page 3 of 3");
        assert_eq!(result_ids(&rt), core_page_ids(&rt, SearchSource::All, 400));
        let ids = result_ids(&rt);
        assert!(ids.iter().any(|id| id == "c0259"));
        assert!(ids.iter().any(|id| id == "t0249"));
        assert!(element_disabled(&rt, "search-next"));
        assert!(!element_disabled(&rt, "search-prev"));
        click(&mut rt, "search-next");
        assert_eq!(rt.state.search_page.shown_offset, 400);

        // Hit 401 is span t0200. Its seek uses the matching word, not the span start.
        assert_eq!(rt.state.results[1]["id"], "t0200");
        click(&mut rt, "result-1");
        assert_eq!(rt.state.snapshot.transport.position_ms, 201_833);
        click(&mut rt, "result-0");
        assert_eq!(rt.state.snapshot.transport.position_ms, 201_000);

        click(&mut rt, "search-prev");
        assert_eq!(rt.state.search_page.shown_offset, 200);
        assert_eq!(element_text(&rt, "search-page-status"), "Page 2 of 3");
    }

    #[test]
    fn search_page_resets_for_new_scope_and_clamps_after_project_changes() {
        let mut rt = runtime(1480.0, 940.0);
        rt.state.dispatch(
            json!({"command":"import_project","project":paged_project("paged", 260, 250)}),
        );
        settle(&mut rt);
        rt.state.search = TextEdit::new("needle");
        rt.frame(0.016);
        click(&mut rt, "search-next");
        assert_eq!(rt.state.search_page.shown_offset, 200);

        click(&mut rt, "filter-chat");
        assert_eq!(rt.state.search_page.shown_offset, 0);
        assert_eq!(rt.state.search_page.total, 260);
        click(&mut rt, "search-next");
        assert_eq!(rt.state.results.len(), 60);
        assert_eq!(result_ids(&rt), core_page_ids(&rt, SearchSource::Chat, 200));
        assert!(rt.state.results.iter().all(|hit| hit["source"] == "chat"));

        rt.state.search = TextEdit::new("needle chat");
        rt.frame(0.016);
        assert_eq!(rt.state.search_page.shown_offset, 0);
        assert_eq!(rt.state.search_page.total, 260);

        rt.state.search = TextEdit::new("needle");
        click(&mut rt, "filter-all");
        assert_eq!(rt.state.search_page.total, 510);
        click(&mut rt, "search-next");
        click(&mut rt, "search-next");
        assert_eq!(rt.state.search_page.shown_offset, 400);

        // A chat offset keeps the page and fetches the moved chat times again.
        rt.state
            .dispatch(json!({"command":"set_chat_delay","delay_ms":250}));
        settle(&mut rt);
        assert_eq!(rt.state.search_page.shown_offset, 400);
        assert_eq!(rt.state.results[0]["id"], "c0200");
        assert_eq!(rt.state.results[0]["time_ms"], 201_250);
        click(&mut rt, "result-0");
        assert_eq!(rt.state.snapshot.transport.position_ms, 201_250);
        rt.state
            .dispatch(json!({"command":"set_chat_delay","delay_ms":0}));
        settle(&mut rt);

        // Fewer hits in the same project clamp the page to the new last page.
        rt.state.dispatch(
            json!({"command":"import_project","project":paged_project("paged", 150, 150),"discard_unsaved":true}),
        );
        settle(&mut rt);
        assert_eq!(rt.state.search_page.total, 300);
        assert_eq!(rt.state.search_page.shown_offset, 200);
        assert_eq!(rt.state.results.len(), 100);
        assert_eq!(element_text(&rt, "search-page-status"), "Page 2 of 2");

        // A different project starts again at the first page.
        rt.state.dispatch(
            json!({"command":"import_project","project":paged_project("other", 260, 250),"discard_unsaved":true}),
        );
        settle(&mut rt);
        assert_eq!(rt.state.search_page.total, 510);
        assert_eq!(rt.state.search_page.shown_offset, 0);
        assert_eq!(result_ids(&rt), core_page_ids(&rt, SearchSource::All, 0));

        rt.state.search = TextEdit::new("");
        rt.frame(0.016);
        assert!(rt.state.results.is_empty());
        assert!(rt.find("search-pager").is_none());
    }

    #[test]
    fn save_shortcut_prefills_project_path_instead_of_stale_import_url() {
        let mut rt = runtime(1120.0, 760.0);
        rt.update(|s, tx| {
            s.input = TextEdit::new("https://example.invalid/stale-vod");
            s.snapshot.project_path = Some("/project/current.cliptit.json".into());
            assert!(on_key(
                s,
                &KeyEvent {
                    key: Key::Command('s'),
                    mods: Mods {
                        cmd: true,
                        ..Mods::default()
                    },
                },
                tx
            ));
        });
        assert_eq!(rt.state.input.text, "/project/current.cliptit.json");
        rt.frame(0.016);
        click(&mut rt, "close-dialog");

        rt.update(|s, tx| {
            s.input = TextEdit::new("https://example.invalid/stale-vod");
            s.snapshot.project_path = None;
            assert!(on_key(
                s,
                &KeyEvent {
                    key: Key::Command('s'),
                    mods: Mods {
                        cmd: true,
                        ..Mods::default()
                    },
                },
                tx
            ));
        });
        assert!(rt.state.input.text.is_empty());
    }

    #[test]
    fn marker_cancel_and_timeline_buttons_own_activation_keys() {
        let mut rt = runtime(1480.0, 940.0);
        let before = rt.state.snapshot.project.markers.len();
        press(&mut rt, Key::Text("m".into()));
        focus(&mut rt, "marker-cancel");
        press(&mut rt, Key::Enter);
        assert!(rt.state.dialog.is_none());
        assert_eq!(rt.state.snapshot.project.markers.len(), before);
        rt.state
            .dispatch(json!({"command":"select_range","start_ms":50,"end_ms":300}));
        focus(&mut rt, "zoom-in");
        let full = rt.state.snapshot.timeline.end_ms;
        press(&mut rt, Key::Text(" ".into()));
        assert!(!transport(&rt).playing);
        assert!(rt.state.snapshot.timeline.end_ms < full);
        press(&mut rt, Key::Enter);
        assert_eq!(rt.state.snapshot.project.markers.len(), before);
        assert!(rt.state.snapshot.selection.is_some());
    }

    #[test]
    fn explicit_rate_choice_survives_pause_after_shuttling() {
        let mut rt = runtime(1480.0, 940.0);
        press(&mut rt, Key::Text("j".into()));
        assert_eq!(transport(&rt).rate, 1.0);
        assert!(!transport(&rt).playing);
        rt.state.seek(50_000);
        press(&mut rt, Key::Text("l".into()));
        press(&mut rt, Key::Text("l".into()));
        assert_eq!(transport(&rt).rate, 2.0);
        click(&mut rt, "playback-rate");
        click(&mut rt, "playback-rate");
        press(&mut rt, Key::Text("k".into()));
        assert_eq!(transport(&rt).rate, 1.5);
        assert!(!transport(&rt).playing);
        press(&mut rt, Key::Text("j".into()));
        click(&mut rt, "playback-rate");
        assert_eq!(transport(&rt).rate, 1.0);
    }

    #[test]
    fn failed_save_preserves_the_pending_replacement_and_can_retry() {
        let dir = TempDir::new("replacement-retry");
        let path = dir.0.join("test.cliptit.json");
        let mut rt = runtime(1480.0, 940.0);
        rt.state
            .dispatch(json!({"command":"save_project","path":path}));
        add_marker(&mut rt);
        let edited = rt.state.snapshot.project.clone();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        rt.update(|s, _| s.dispatch(json!({"command":"new_project"})));
        settle(&mut rt);
        click(&mut rt, "confirm-save");
        assert!(matches!(rt.state.confirm, Some(Confirm::Replace { .. })));
        assert!(rt.find("confirm-error").is_some());
        assert_eq!(rt.state.snapshot.project, edited);
        assert!(rt.state.snapshot.dirty);
        std::fs::remove_dir(&path).unwrap();
        settle(&mut rt);
        click(&mut rt, "confirm-save");
        assert!(rt.state.confirm.is_none());
        assert_ne!(rt.state.snapshot.project.id, edited.id);
        assert_eq!(Project::load(&path).unwrap(), edited);
    }

    #[test]
    fn failed_search_clears_old_hits_and_recovers_without_touching_editor_errors() {
        let mut rt = runtime(1480.0, 940.0);
        rt.state.search = TextEdit::new("duck");
        settle(&mut rt);
        assert!(!rt.state.results.is_empty());
        rt.state.search = TextEdit::new("x".repeat(4097));
        settle(&mut rt);
        assert!(rt.state.results.is_empty());
        assert!(rt.find("search-error").is_some());
        assert!(rt.state.error.is_none());
        rt.state.search = TextEdit::new("duck");
        settle(&mut rt);
        assert!(rt.find("search-error").is_none());
        assert!(!rt.state.results.is_empty());
    }

    #[test]
    fn same_path_project_replacement_restores_decoder_clock() {
        let mut rt = runtime(1120.0, 760.0);
        let path = std::env::temp_dir().join(format!(
            "cliptit-ui-clock-{}-{}.media",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        std::fs::write(&path, b"not real media").unwrap();
        let mut project = test_project("clock", 60_000);
        project.media_path = Some(path.to_string_lossy().into_owned());
        rt.state
            .dispatch(json!({"command":"import_project","project":project.clone()}));
        rt.frame(0.016);
        assert!(rt.state.player.is_some());
        assert!(rt.state.snapshot.transport.external_clock);

        let previous_player = rt.state.player.clone().unwrap();
        rt.state
            .dispatch(json!({"command":"import_project","project":project,"discard_unsaved":true}));
        assert!(!rt.state.snapshot.transport.external_clock);
        rt.frame(0.016);
        assert!(rt.state.player.is_some());
        assert!(rt.state.snapshot.transport.external_clock);
        assert!(!std::ptr::eq(
            previous_player.source(),
            rt.state.player.as_ref().unwrap().source()
        ));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    #[ignore = "controlled editor playback CPU benchmark"]
    fn benchmark_editor_playback() {
        for count in [3, 150] {
            let mut project = Engine::demo().snapshot().project;
            let mut clip = project.markers[0].clone();
            project.markers.clear();
            for i in 0..count {
                clip.id = format!("moment-{i}");
                clip.label = format!("Demo moment {i}");
                clip.start_ms += 10;
                project.markers.push(clip.clone());
            }
            let mut rt = runtime_with(Engine::new(project), 1480., 940.);
            rt.state
                .dispatch(json!({"command":"open_editor","marker_id":"moment-0"}));
            for track in 1..3 {
                rt.state.dispatch(json!({"command":"editor","action":{"op":"apply","action":{"op":"insert","track":track,"at_ms":0,"start_ms":1000*track,"end_ms":25000}}}));
            }
            rt.state
                .dispatch(json!({"command":"editor","action":{"op":"play"}}));
            rt.invalidate();
            settle(&mut rt);
            let mut samples = Vec::new();
            for _ in 0..90 {
                let start = std::time::Instant::now();
                let cpu = rune::thread_cpu_mark().unwrap();
                rt.frame(1. / 60.);
                samples.push(rune::thread_cpu_since(cpu).unwrap() / 1_000_000.);
                std::thread::sleep(
                    Duration::from_secs_f64(1. / 60.).saturating_sub(start.elapsed()),
                );
            }
            assert!(rt.state.snapshot.editor.as_ref().unwrap().position_ms >= 1400);
            samples.sort_by(f64::total_cmp);
            eprintln!(
                "editor {count} moments, 3 tracks, 90 frames, UI thread CPU median {:.4} ms, p95 {:.4} ms",
                samples[45], samples[85]
            );
        }
    }

    fn subtitle_runtime() -> Runtime<State> {
        let mut rt = runtime(1480., 940.);
        settle(&mut rt);
        click(&mut rt, "open-clip-demo-marker-duck");
        click(&mut rt, "edit-subtitles");
        click(&mut rt, "cc-generate");
        settle(&mut rt);
        rt
    }

    fn subtitle_track(rt: &Runtime<State>) -> &cliptit_core::SubtitleTrack {
        &rt.state.snapshot.sequence.as_ref().unwrap().subtitles
    }

    #[test]
    fn subtitle_word_row_cuts_drags_and_merges_in_single_steps() {
        let mut rt = subtitle_runtime();
        let original = subtitle_track(&rt).clone();
        assert_eq!(original.cues[1].text, "Wait");
        assert_eq!(original.cues[2].text, "the duck has a health bar!");
        let key = format!("cc-token-{}-2", original.cues[0].id);
        let original_width = rect(&rt, &key)[2];
        click(&mut rt, "cc-word-zoom");
        settle(&mut rt);
        assert!(rect(&rt, &key)[2] > original_width * 2.);
        click(&mut rt, &key);
        settle(&mut rt);
        let split = subtitle_track(&rt).clone();
        assert_eq!(split.cues[0].text, "I can");
        assert_eq!(split.cues[1].text, "make this");
        let handle = format!("cc-divider-{}", split.cues[1].id);
        let (x, y) = rt.find(&handle).unwrap();
        let target = rect(&rt, &format!("cc-token-{}-1", split.cues[1].id))[0];
        rt.pointer_down(x, y);
        rt.pointer_move(target, y);
        rt.frame(0.016);
        assert_eq!(subtitle_track(&rt), &split);
        rt.pointer_up(target, y);
        settle(&mut rt);
        assert_eq!(subtitle_track(&rt).cues[0].text, "I can make");
        assert_eq!(subtitle_track(&rt).cues[1].text, "this");
        click(&mut rt, "edit-undo");
        settle(&mut rt);
        assert_eq!(subtitle_track(&rt), &split);
        click(&mut rt, &handle);
        settle(&mut rt);
        assert_eq!(subtitle_track(&rt), &original);
        click(&mut rt, "cc-punctuation");
        click(&mut rt, "cc-generate");
        click(&mut rt, "cc-replace");
        settle(&mut rt);
        assert_eq!(subtitle_track(&rt).cues[0].text, "I can make this.");
        assert_eq!(subtitle_track(&rt).cues[1].text, "Wait,");
    }

    fn type_subtitle(rt: &mut Runtime<State>, text: &str) {
        click(rt, "cc-inline");
        rt.key(KeyEvent {
            key: Key::Command('a'),
            mods: Mods {
                cmd: true,
                ..Default::default()
            },
        });
        press(rt, Key::Text(text.into()));
    }

    #[test]
    fn subtitle_drag_counts_the_untimed_left_cue_before_the_right_word() {
        let mut project = subtitle_runtime().state.snapshot.project.clone();
        let cues = &mut project
            .sequences
            .get_mut("demo-marker-duck")
            .unwrap()
            .subtitles
            .cues;
        cues[1].text = "one two three".into();
        cues[1].words.clear();
        let right = cues[2].id.clone();
        let mut rt = runtime_with(Engine::new(project), 1480., 940.);
        settle(&mut rt);
        click(&mut rt, "open-clip-demo-marker-duck");
        click(&mut rt, "edit-subtitles");
        click(&mut rt, "cc-word-zoom");
        settle(&mut rt);
        let (x, y) = rt.find(&format!("cc-divider-{right}")).unwrap();
        let target = rect(&rt, &format!("cc-token-{right}-1"))[0];
        rt.pointer_down(x, y);
        rt.pointer_move(target, y);
        rt.frame(0.016);
        rt.pointer_up(target, y);
        settle(&mut rt);
        assert_eq!(subtitle_track(&rt).cues[1].text, "one two three the");
        assert_eq!(subtitle_track(&rt).cues[2].text, "duck has a health bar!");
    }

    #[test]
    fn subtitle_inline_blur_preserves_the_first_divider_drag() {
        let mut rt = subtitle_runtime();
        let id = subtitle_track(&rt).cues[0].id.clone();
        click(&mut rt, "cc-word-zoom");
        settle(&mut rt);
        click(&mut rt, &format!("cc-token-{id}-2"));
        settle(&mut rt);
        type_subtitle(&mut rt, "try this");
        let right = &subtitle_track(&rt).cues[1].id;
        let (x, y) = rt.find(&format!("cc-divider-{right}")).unwrap();
        let target = rect(&rt, &format!("cc-token-{right}-1"))[0];
        rt.pointer_down(x, y);
        rt.frame(0.016);
        rt.pointer_move(target, y);
        rt.frame(0.016);
        rt.pointer_up(target, y);
        settle(&mut rt);
        assert_eq!(subtitle_track(&rt).cues[0].text, "I can try");
        assert_eq!(subtitle_track(&rt).cues[1].text, "this");
        click(&mut rt, "edit-undo");
        assert_eq!(subtitle_track(&rt).cues[1].text, "try this");
    }

    #[test]
    fn subtitle_inline_owns_keys_applies_on_enter_or_blur_and_cancels_on_escape() {
        let mut rt = subtitle_runtime();
        let original = subtitle_track(&rt).clone();
        type_subtitle(&mut rt, "Try");
        press(&mut rt, Key::Text(" ".into()));
        press(&mut rt, Key::Text("s".into()));
        assert!(!rt.state.snapshot.editor.as_ref().unwrap().playing);
        assert_eq!(subtitle_track(&rt), &original);
        press(&mut rt, Key::Enter);
        settle(&mut rt);
        assert_eq!(subtitle_track(&rt).cues[0].text, "Try s");
        type_subtitle(&mut rt, "Cancel");
        press(&mut rt, Key::Escape);
        settle(&mut rt);
        assert_eq!(subtitle_track(&rt).cues[0].text, "Try s");
        type_subtitle(&mut rt, "Keep this");
        click(&mut rt, "cc-preset");
        settle(&mut rt);
        click(&mut rt, "cc-option-1");
        settle(&mut rt);
        assert_eq!(subtitle_track(&rt).cues[0].text, "Keep this");
        assert_eq!(
            subtitle_track(&rt).style,
            cliptit_core::SubtitleStyle::blue()
        );
        click(&mut rt, "edit-undo");
        click(&mut rt, "edit-undo");
        assert_eq!(subtitle_track(&rt).cues[0].text, "Try s");
    }

    #[test]
    fn subtitle_picker_keeps_the_current_font_with_different_case() {
        let mut rt = subtitle_runtime();
        for font in ["lilita one", "menlo"] {
            if font == "menlo" && !cfg!(target_os = "macos") {
                continue;
            }
            let style = cliptit_core::SubtitleStyle {
                font: font.into(),
                ..cliptit_core::SubtitleStyle::comic()
            };
            rt.update(|s, _| s.dispatch(json!({
                "command":"editor","action":{"op":"subtitles","action":{"op":"set_style","style":style}}
            })));
            settle(&mut rt);
            let version = rt.state.snapshot.editor.as_ref().unwrap().version;
            click(&mut rt, "cc-font");
            settle(&mut rt);
            press(&mut rt, Key::Enter);
            settle(&mut rt);
            assert!(rt.find("cc-dropdown").is_none());
            assert_eq!(subtitle_track(&rt).style, style);
            assert_eq!(rt.state.snapshot.editor.as_ref().unwrap().version, version);
        }
    }

    #[test]
    fn subtitle_picker_searches_fonts_and_saves_reusable_styles() {
        let dir = TempDir::new("subtitle-presets");
        let mut rt = subtitle_runtime();
        rt.state.settings_path = dir.0.join("settings.json");
        click(&mut rt, "cc-font");
        settle(&mut rt);
        assert_inside_window("font menu", rect(&rt, "cc-dropdown"), 1480., 940.);
        press(&mut rt, Key::Text("no such typeface".into()));
        settle(&mut rt);
        assert!(has_text(&rt, "No matches"));
        press(&mut rt, Key::Escape);
        settle(&mut rt);
        assert!(rt.find("cc-dropdown").is_none());
        assert_eq!(subtitle_track(&rt).style.font, "Bangers");

        click(&mut rt, "cc-font");
        settle(&mut rt);
        let font = if cfg!(target_os = "macos") {
            "Menlo"
        } else {
            "IBM Plex Sans"
        };
        press(&mut rt, Key::Text(font.to_lowercase()));
        settle(&mut rt);
        assert!(has_text(&rt, font));
        press(&mut rt, Key::Enter);
        settle(&mut rt);
        assert_eq!(subtitle_track(&rt).style.font, font);
        click(&mut rt, "cc-size-plus");
        let style = subtitle_track(&rt).style.clone();
        let version = rt.state.snapshot.editor.as_ref().unwrap().version;
        click(&mut rt, "cc-save-preset");
        settle(&mut rt);
        press(&mut rt, Key::Text("My captions".into()));
        click(&mut rt, "cc-apply");
        settle(&mut rt);
        assert!(has_text(&rt, "My captions"));
        assert_eq!(rt.state.snapshot.editor.as_ref().unwrap().version, version);
        let saved = cliptit_core::Settings::load(&rt.state.settings_path).unwrap();
        assert_eq!(saved.subtitle_presets[0].style, style);
        assert_eq!(saved.subtitle_presets[0].name, "My captions");
        click(&mut rt, "cc-save-preset");
        settle(&mut rt);
        press(&mut rt, Key::Text("MY CAPTIONS".into()));
        press(&mut rt, Key::Enter);
        settle(&mut rt);
        assert!(has_text(&rt, "in use"));
        click(&mut rt, "cc-cancel");

        let engine = Engine::with_settings(Engine::demo().snapshot().project, saved);
        let mut rt = runtime_with(engine, 1480., 940.);
        settle(&mut rt);
        click(&mut rt, "open-clip-demo-marker-duck");
        click(&mut rt, "edit-subtitles");
        settle(&mut rt);
        click(&mut rt, "cc-preset");
        settle(&mut rt);
        press(&mut rt, Key::Down);
        press(&mut rt, Key::Down);
        press(&mut rt, Key::Enter);
        settle(&mut rt);
        assert_eq!(subtitle_track(&rt).style, style);
        click(&mut rt, "edit-undo");
        assert_eq!(
            subtitle_track(&rt).style,
            cliptit_core::SubtitleStyle::comic()
        );
    }

    #[test]
    fn subtitle_workflow_uses_shared_history_and_leaves_the_transcript_alone() {
        let mut rt = runtime(1480., 940.);
        settle(&mut rt);
        let source = rt.state.snapshot.project.transcript.clone();
        click(&mut rt, "open-clip-demo-marker-duck");
        click(&mut rt, "edit-subtitles");
        settle(&mut rt);
        click(&mut rt, "cc-generate");
        settle(&mut rt);
        let track = |rt: &Runtime<State>| {
            rt.state
                .snapshot
                .sequence
                .as_ref()
                .unwrap()
                .subtitles
                .clone()
        };
        let generated = track(&rt);
        assert_eq!(generated.cues[0].text, "I can make this");
        assert!(rt.find("edit-caption-overlay").is_some());
        click(&mut rt, "cc-next");
        settle(&mut rt);
        assert!(track(&rt).cues[0].text.contains("Wait"));
        click(&mut rt, "cc-word-3");
        settle(&mut rt);
        assert_eq!(track(&rt).cues[0].text, "I can make this");
        assert_eq!(rt.state.snapshot.editor.as_ref().unwrap().position_ms, 2800);
        click(&mut rt, "cc-preset");
        settle(&mut rt);
        click(&mut rt, "cc-option-1");
        assert_eq!(track(&rt).style, cliptit_core::SubtitleStyle::blue());
        click(&mut rt, "cc-font");
        settle(&mut rt);
        click(&mut rt, "cc-option-2");
        assert_eq!(track(&rt).style.font, "IBM Plex Sans");
        click(&mut rt, "cc-fill-color");
        settle(&mut rt);
        click(&mut rt, "cc-swatch-5");
        click(&mut rt, "cc-apply");
        assert_eq!(track(&rt).style.fill, "#FF5858");
        click(&mut rt, "cc-edit");
        settle(&mut rt);
        press(&mut rt, Key::Text("Fun moment!".into()));
        press(&mut rt, Key::Enter);
        settle(&mut rt);
        assert_eq!(track(&rt).cues[1].text, "Fun moment!");
        click(&mut rt, "cc-generate");
        assert_eq!(track(&rt).cues[1].text, "Fun moment!");
        click(&mut rt, "cc-keep");
        press(&mut rt, Key::Delete);
        settle(&mut rt);
        assert_eq!(track(&rt).cues.len(), generated.cues.len() - 1);
        click(&mut rt, "edit-undo");
        assert_eq!(track(&rt).cues[1].text, "Fun moment!");
        click(&mut rt, "edit-video");
        assert!(rt.find("edit-caption-overlay").is_some());
        assert_eq!(rt.state.snapshot.project.transcript, source);
        assert_eq!(
            rt.state.snapshot.sequence.as_ref().unwrap().segments.len(),
            1
        );
    }

    #[test]
    fn subtitle_selection_follows_seek_but_a_stale_text_edit_cannot_replace_a_new_cue() {
        let mut rt = runtime(1480., 940.);
        settle(&mut rt);
        click(&mut rt, "open-clip-demo-marker-duck");
        click(&mut rt, "edit-subtitles");
        click(&mut rt, "cc-generate");
        let api = rt.state.engine.clone();
        api.execute_json(json!({"command":"editor","action":{"op":"seek","position_ms":3010}}))
            .unwrap();
        settle(&mut rt);
        click(&mut rt, "cc-edit");
        settle(&mut rt);
        assert_eq!(
            element_text(&rt, "cc-inline"),
            rt.state.snapshot.sequence.as_ref().unwrap().subtitles.cues[1].text
        );
        let id = rt.state.snapshot.sequence.as_ref().unwrap().subtitles.cues[1]
            .id
            .clone();
        api.execute_json(json!({"command":"editor","action":{"op":"subtitles","action":{"op":"delete","id":id}}})).unwrap();
        settle(&mut rt);
        let version = api.status().editor.unwrap().version;
        press(&mut rt, Key::Enter);
        assert!(
            rt.state
                .error
                .as_deref()
                .unwrap()
                .contains("sequence changed")
        );
        assert_eq!(api.status().editor.unwrap().version, version);
        press(&mut rt, Key::Escape);
        assert!(rt.state.error.is_none());
        click(&mut rt, "cc-add");
        settle(&mut rt);
        press(&mut rt, Key::Text("Another moment".into()));
        press(&mut rt, Key::Enter);
        settle(&mut rt);
        let cue = &rt.state.snapshot.sequence.as_ref().unwrap().subtitles.cues[1];
        assert_eq!(cue.text, "Another moment");
        assert_eq!(cue.start_ms, 3010);
    }

    #[test]
    fn subtitle_selection_keeps_its_id_in_a_gap_and_end_holds_the_final_caption() {
        let mut rt = runtime(1480., 940.);
        settle(&mut rt);
        click(&mut rt, "open-clip-demo-marker-duck");
        click(&mut rt, "edit-subtitles");
        let api = rt.state.engine.clone();
        let add = |text: &str, start: u64, end: u64| {
            api.execute_json(json!({"command":"editor","action":{"op":"subtitles","action":{"op":"add","text":text,"start_ms":start,"end_ms":end}}})).unwrap()
        };
        add("A", 0, 1000);
        add("B", 2000, 3000);
        add("C", 24000, 25600);
        let seek = |at: u64| {
            api.execute_json(json!({"command":"editor","action":{"op":"seek","position_ms":at}}))
                .unwrap()
        };
        seek(2500);
        settle(&mut rt);
        seek(3000);
        settle(&mut rt);
        assert!(rt.find("edit-caption-overlay").is_none());
        let id = rt.state.snapshot.sequence.as_ref().unwrap().subtitles.cues[0]
            .id
            .clone();
        api.execute_json(json!({"command":"editor","action":{"op":"subtitles","action":{"op":"delete","id":id}}})).unwrap();
        settle(&mut rt);
        press(&mut rt, Key::Delete);
        settle(&mut rt);
        let seq = rt.state.snapshot.sequence.as_ref().unwrap();
        assert_eq!(seq.subtitles.cues.len(), 1);
        assert_eq!(seq.subtitles.cues[0].text, "C");
        seek(25600);
        settle(&mut rt);
        assert!(rt.find("edit-caption-overlay").is_some());
        click(&mut rt, "cc-edit");
        settle(&mut rt);
        press(&mut rt, Key::Text("  ".into()));
        press(&mut rt, Key::Enter);
        assert!(rt.state.error.is_some());
        press(&mut rt, Key::Escape);
        settle(&mut rt);
        assert!(rt.state.error.is_none() && rt.state.dialog.is_none());
    }

    #[test]
    fn subtitle_lane_drag_moves_and_trims_at_minimum_window_size() {
        let mut rt = runtime(1120., 760.);
        settle(&mut rt);
        click(&mut rt, "open-clip-demo-marker-duck");
        click(&mut rt, "cc-open");
        click(&mut rt, "cc-generate");
        settle(&mut rt);
        let cue = |rt: &Runtime<State>| {
            rt.state.snapshot.sequence.as_ref().unwrap().subtitles.cues[0].clone()
        };
        let original = cue(&rt);
        let key = format!("cc-block-{}", original.id);
        let (x, y) = rt.find(&key).unwrap();
        rt.pointer_down(x, y);
        rt.pointer_move(x + 16., y);
        rt.frame(0.016);
        rt.pointer_up(x + 16., y);
        settle(&mut rt);
        let moved = cue(&rt);
        assert!(moved.start_ms > 0);
        assert_eq!(moved.end_ms - moved.start_ms, original.end_ms);
        assert_eq!(moved.words[0].start_ms, moved.start_ms);
        let [x, y, w, h] = rect(&rt, &key);
        rt.pointer_down(x + w - 4., y + h / 2.);
        rt.pointer_move(x + w + 12., y + h / 2.);
        rt.frame(0.016);
        rt.pointer_up(x + w + 12., y + h / 2.);
        settle(&mut rt);
        assert_eq!(cue(&rt).start_ms, moved.start_ms);
        assert!(cue(&rt).end_ms > moved.end_ms);
        click(&mut rt, "edit-undo");
        assert_eq!(cue(&rt), moved);
        click(&mut rt, "edit-undo");
        assert_eq!(cue(&rt), original);
    }

    #[test]
    fn native_edit_shortcuts_and_snapped_no_op_keep_history() {
        let mut rt = runtime(1480., 940.);
        settle(&mut rt);
        click(&mut rt, "open-clip-demo-marker-duck");
        click(&mut rt, "sequence-ruler");
        press(&mut rt, Key::Text("s".into()));
        for (shift, count) in [(false, 1), (true, 2)] {
            rt.key(KeyEvent {
                key: Key::Command('z'),
                mods: Mods {
                    cmd: true,
                    shift,
                    ..Default::default()
                },
            });
            settle(&mut rt);
            assert_eq!(
                rt.state.snapshot.sequence.as_ref().unwrap().segments.len(),
                count
            );
        }
        let before = rt.state.snapshot.editor.as_ref().unwrap().version;
        let id = &rt.state.snapshot.sequence.as_ref().unwrap().segments[1].id;
        let (x, y) = rt.find(&format!("segment-{id}")).unwrap();
        rt.pointer_down(x, y);
        rt.pointer_move(x + 5., y);
        rt.frame(0.016);
        rt.pointer_up(x + 5., y);
        settle(&mut rt);
        assert_eq!(rt.state.snapshot.editor.as_ref().unwrap().version, before);
    }

    #[test]
    fn animated_drag_uses_original_offset_and_navigation_includes_endpoint_keys() {
        let mut rt = runtime(1480., 940.);
        settle(&mut rt);
        click(&mut rt, "open-clip-demo-marker-duck");
        click(&mut rt, "sequence-ruler");
        click(&mut rt, "split");
        click(&mut rt, "key-volume");
        press(&mut rt, Key::Home);
        click(&mut rt, "volume-next");
        assert_eq!(
            rt.state.snapshot.editor.as_ref().unwrap().position_ms,
            12800
        );
        editor::seek(&mut rt.state, 14000);
        click(&mut rt, "edit-play");
        let (x, y) = rt.find("adjust-volume").unwrap();
        rt.pointer_down(x, y);
        rt.frame(0.016);
        let e = rt.state.snapshot.editor.as_ref().unwrap();
        assert!(!e.playing);
        let offset = e.position_ms - 12800;
        editor::seek(&mut rt.state, 19000);
        rt.pointer_move(x - 8., y);
        rt.frame(0.016);
        rt.pointer_up(x - 8., y);
        settle(&mut rt);
        let keys = &rt.state.snapshot.sequence.as_ref().unwrap().segments[1].volume_keys;
        assert_eq!(keys.last().unwrap().offset_ms, offset);
    }

    #[test]
    fn a_new_in_survives_an_older_draft_and_stale_preview_is_rejected() {
        let mut rt = runtime(1480., 940.);
        rt.state.seek(1000);
        press(&mut rt, Key::Text("m".into()));
        rt.state
            .engine
            .execute_json(json!({"command":"set_in"}))
            .unwrap();
        press(&mut rt, Key::Enter);
        assert_eq!(rt.state.engine.status().pending_in_ms, Some(1000));
        let generation = rt.state.snapshot.project_generation;
        let pressed = std::time::Instant::now();
        transport_keys::press_arrow(&mut rt.state, 1, pressed);
        transport_keys::tick(&mut rt.state, pressed + transport_keys::HOLD_DELAY);
        let project = rt.state.snapshot.project.clone();
        rt.state
            .engine
            .execute_json(
                json!({"command":"import_project","project":project,"discard_unsaved":true}),
            )
            .unwrap();
        rt.state.preview_clip(1000, 2000, generation);
        assert!(!transport(&rt).playing);
        assert!(transport(&rt).preview_end_ms.is_none());
    }

    #[test]
    fn editor_uses_source_transport_keys_without_moving_source() {
        let mut rt = runtime(1480., 940.);
        settle(&mut rt);
        click(&mut rt, "open-clip-demo-marker-duck");
        let source = transport(&rt).position_ms;
        let e = |rt: &Runtime<State>| rt.state.snapshot.editor.clone().unwrap();
        press(&mut rt, Key::Right);
        release_key(&mut rt, Key::Right);
        assert_eq!(e(&rt).position_ms, 34);
        assert!(!rt.state.keys.hold_active());
        press(&mut rt, Key::Left);
        release_key(&mut rt, Key::Left);
        assert_eq!(e(&rt).position_ms, 0);
        rt.key(KeyEvent {
            key: Key::Right,
            mods: Mods {
                shift: true,
                ..Default::default()
            },
        });
        rt.frame(0.016);
        assert_eq!(e(&rt).position_ms, 5000);
        press(&mut rt, Key::Left);
        transport_keys::tick(
            &mut rt.state,
            std::time::Instant::now() + transport_keys::HOLD_DELAY,
        );
        assert!(e(&rt).playing);
        assert_eq!(e(&rt).rate, -0.5);
        release_key(&mut rt, Key::Left);
        assert!(!e(&rt).playing);
        assert_eq!(e(&rt).rate, 1.);
        for (key, rate) in [
            ("j", -1.),
            ("j", -2.),
            ("l", 1.),
            ("l", 2.),
            ("l", 4.),
            ("l", 8.),
        ] {
            press(&mut rt, Key::Text(key.into()));
            assert!(e(&rt).playing);
            assert_eq!(e(&rt).rate, rate);
        }
        press(&mut rt, Key::Text("k".into()));
        assert!(!e(&rt).playing);
        assert_eq!(e(&rt).rate, 1.);
        press(&mut rt, Key::Text(" ".into()));
        assert!(e(&rt).playing);
        press(&mut rt, Key::Text(" ".into()));
        assert!(!e(&rt).playing);
        press(&mut rt, Key::End);
        assert_eq!(e(&rt).position_ms, e(&rt).duration_ms);
        press(&mut rt, Key::Home);
        assert_eq!(e(&rt).position_ms, 0);
        press(&mut rt, Key::Right);
        transport_keys::tick(
            &mut rt.state,
            std::time::Instant::now() + transport_keys::HOLD_DELAY,
        );
        assert_eq!(e(&rt).rate, 0.5);
        rt.window_focus(false);
        rt.frame(0.016);
        assert!(!e(&rt).playing);
        assert_eq!(transport(&rt).position_ms, source);
    }

    #[test]
    fn editor_marker_keys_use_sequence_time_and_escape_clears_before_leaving() {
        let mut rt = runtime(1480., 940.);
        settle(&mut rt);
        click(&mut rt, "open-clip-demo-marker-duck");
        let count = rt.state.snapshot.project.markers.len();
        press(&mut rt, Key::Text("m".into()));
        assert!(rt.state.dialog == Some(Dialog::Marker));
        press(&mut rt, Key::Text("j".into()));
        press(&mut rt, Key::Enter);
        assert!(rt.state.dialog.is_none());
        assert_eq!(rt.state.snapshot.project.markers[count].start_ms, 337400);
        assert_eq!(rt.state.snapshot.project.markers[count].label, "j");
        press(&mut rt, Key::Text("i".into()));
        press(&mut rt, Key::Escape);
        assert!(
            rt.state
                .snapshot
                .editor
                .as_ref()
                .unwrap()
                .pending_in_ms
                .is_none()
        );
        press(&mut rt, Key::Text("i".into()));
        assert!(element_disabled(&rt, "edit-zoom-out"));
        press(&mut rt, Key::Text("+".into()));
        assert!(!element_disabled(&rt, "edit-zoom-out"));
        press(&mut rt, Key::Text("-".into()));
        assert!(element_disabled(&rt, "edit-zoom-out"));
        editor::seek(&mut rt.state, 3000);
        press(&mut rt, Key::Text("o".into()));
        press(&mut rt, Key::Enter);
        let project = &rt.state.snapshot.project;
        assert_eq!(project.markers.len(), count + 2);
        assert_eq!(
            project.sequences[&project.markers[count + 1].id].duration_ms(),
            3000
        );
        press(&mut rt, Key::Text("i".into()));
        editor::seek(&mut rt.state, 5000);
        press(&mut rt, Key::Text("m".into()));
        press(&mut rt, Key::Enter);
        let project = &rt.state.snapshot.project;
        assert_eq!(
            project.sequences[&project.markers[count + 2].id].duration_ms(),
            2000
        );
        press(&mut rt, Key::Escape);
        assert!(rt.state.snapshot.editor.is_none());
    }

    #[test]
    fn editor_double_click_cut_keyframe_append_and_save_state() {
        let mut rt = runtime(1480., 940.);
        settle(&mut rt);
        click(&mut rt, "marker-label-demo-marker-duck");
        click(&mut rt, "marker-label-demo-marker-duck");
        settle(&mut rt);
        assert!(rt.state.snapshot.editor.is_some());
        let pos = rt.state.snapshot.transport.position_ms;
        click(&mut rt, "sequence-ruler");
        click(&mut rt, "split");
        assert_eq!(
            rt.state.snapshot.sequence.as_ref().unwrap().segments.len(),
            2
        );
        click(&mut rt, "edit-vertical");
        assert!(rt.state.snapshot.sequence.as_ref().unwrap().vertical);
        rt.state.input = TextEdit::new("existing draft");
        click(&mut rt, "edit-export");
        assert!(matches!(rt.state.dialog, Some(Dialog::Export(_))));
        rt.state.export_path = TextEdit::new("out.mp4");
        assert_eq!(rt.state.input.text, "existing draft");
        click(&mut rt, "close-dialog");
        click(&mut rt, "key-center-x");
        click(&mut rt, "key-center-y");
        click(&mut rt, "key-zoom");
        click(&mut rt, "key-volume");
        click(&mut rt, "segment-end");
        click(&mut rt, "center-x-plus");
        click(&mut rt, "center-y-minus");
        click(&mut rt, "zoom-plus");
        click(&mut rt, "volume-minus");
        click(&mut rt, "track-minus");
        let seq = rt.state.snapshot.sequence.as_ref().unwrap();
        assert_eq!(seq.segments[1].center_x_keys.len(), 2);
        assert_eq!(seq.segments[1].center_y_keys.len(), 2);
        assert_eq!(seq.segments[1].zoom_keys.len(), 2);
        assert_eq!(seq.segments[1].volume_keys.len(), 2);
        assert_eq!(seq.levels[0], 0.95);
        click(&mut rt, "target-1");
        click(&mut rt, "append-demo-marker-duck");
        assert_eq!(
            rt.state.snapshot.sequence.as_ref().unwrap().segments.len(),
            3
        );
        click(&mut rt, "edit-undo");
        assert_eq!(
            rt.state.snapshot.sequence.as_ref().unwrap().segments.len(),
            2
        );
        click(&mut rt, "edit-redo");
        click(&mut rt, "edit-back");
        settle(&mut rt);
        assert!(rt.state.snapshot.editor.is_none());
        assert_eq!(rt.state.snapshot.transport.position_ms, pos);
        click(&mut rt, "open-clip-demo-marker-duck");
        assert_eq!(
            rt.state.snapshot.sequence.as_ref().unwrap().segments.len(),
            3
        );
        press(&mut rt, Key::Escape);
        settle(&mut rt);
        click(&mut rt, "delete-demo-marker-duck");
        assert!(rt.state.confirm.is_some());
        click(&mut rt, "confirm-cancel");
        assert!(
            rt.state
                .snapshot
                .project
                .sequences
                .contains_key("demo-marker-duck")
        );
    }

    #[test]
    fn editor_rejects_drop_on_occupied_track_without_changing_history() {
        let mut rt = runtime(1480., 940.);
        settle(&mut rt);
        click(&mut rt, "open-clip-demo-marker-duck");
        click(&mut rt, "target-1");
        click(&mut rt, "track-minus");
        click(&mut rt, "append-demo-marker-duck");
        settle(&mut rt);
        let before = rt.state.engine.snapshot();
        assert_eq!(before.sequence.as_ref().unwrap().segments[1].track, 1);
        let id = &before.sequence.as_ref().unwrap().segments[1].id;
        let (x, y) = rt.find(&format!("segment-{id}")).unwrap();
        rt.pointer_down(x, y);
        rt.pointer_move(x, y + 64.);
        rt.frame(0.016);
        rt.pointer_up(x, y + 64.);
        settle(&mut rt);
        let after = rt.state.engine.snapshot();
        assert_eq!(
            before.editor.unwrap().version,
            after.editor.unwrap().version
        );
        assert_eq!(before.sequence, after.sequence);
        assert!(rt.state.error.as_deref().unwrap().contains("Track 1"));
    }

    #[test]
    fn editor_drag_split_and_ripple_at_minimum_size() {
        let mut rt = runtime(1120., 760.);
        settle(&mut rt);
        click(&mut rt, "open-clip-demo-marker-duck");
        settle(&mut rt);
        let key = format!(
            "segment-{}",
            rt.state.snapshot.sequence.as_ref().unwrap().segments[0].id
        );
        let (x, y) = rt.find(&key).unwrap();
        rt.pointer_down(x, y);
        rt.pointer_move(x, y - 64.0);
        rt.frame(0.016);
        rt.pointer_up(x, y - 64.0);
        settle(&mut rt);
        assert_eq!(
            rt.state.snapshot.sequence.as_ref().unwrap().segments[0].track,
            1
        );
        click(&mut rt, "sequence-ruler");
        press(&mut rt, Key::Text("s".into()));
        assert_eq!(
            rt.state.snapshot.sequence.as_ref().unwrap().segments.len(),
            2
        );
        click(&mut rt, "swap-left");
        click(&mut rt, "ripple");
        assert_eq!(
            rt.state.snapshot.sequence.as_ref().unwrap().segments.len(),
            1
        );
        assert_eq!(
            rt.state.snapshot.editor.as_ref().unwrap().duration_ms,
            12800
        );
        click(&mut rt, "lift");
        assert_eq!(rt.state.snapshot.editor.as_ref().unwrap().duration_ms, 0);
        click(&mut rt, "append-demo-marker-duck");
        assert_eq!(
            rt.state.snapshot.editor.as_ref().unwrap().duration_ms,
            25600
        );
    }

    #[test]
    fn clip_shortcuts_and_buttons_share_the_api_selection_and_preview() {
        let mut rt = runtime(1120.0, 760.0);
        let before = rt.state.snapshot.project.markers.len();
        let generation = rt.state.source_table.generation;
        rt.state.seek(42_000);
        press(&mut rt, Key::Text("i".into()));
        assert_eq!(rt.state.engine.status().pending_in_ms, Some(42_000));
        press(&mut rt, Key::Text("o".into()));
        assert_eq!(rt.state.engine.status().pending_in_ms, Some(42_000));
        assert!(element_disabled(&rt, "add-clip"));
        rt.state.seek(45_250);
        press(&mut rt, Key::Text("o".into()));
        assert_eq!(rt.state.snapshot.project.markers.len(), before);
        assert_eq!(
            rt.state.engine.status().selection,
            Some(cliptit_core::TimeRange {
                start_ms: 42_000,
                end_ms: 45_250
            })
        );
        assert!(!rt.state.snapshot.dirty);
        click(&mut rt, "preview-range");
        assert_eq!(transport(&rt).preview_end_ms, Some(45_250));
        press(&mut rt, Key::Text(" ".into()));
        assert!(!transport(&rt).playing);
        press(&mut rt, Key::Enter);
        assert!(rt.state.engine.status().selection.is_none());
        assert_eq!(rt.state.snapshot.project.markers.len(), before + 1);
        assert_eq!(rt.state.source_table.generation, generation);
        let saved = rt.state.snapshot.project.markers.last().unwrap().clone();
        assert_eq!((saved.start_ms, saved.end_ms), (42_000, 45_250));
        settle(&mut rt);
        click(&mut rt, &format!("preview-{}", saved.id));
        assert_eq!(transport(&rt).preview_end_ms, Some(45_250));
        press(&mut rt, Key::Text("k".into()));
        rt.state.seek(50_000);
        click(&mut rt, "set-in");
        rt.state.seek(51_000);
        click(&mut rt, "set-out");
        click(&mut rt, "add-clip");
        assert_eq!(rt.state.snapshot.project.markers.len(), before + 2);
        assert!(rt.state.engine.status().selection.is_none());
        click(&mut rt, "set-in");
        press(&mut rt, Key::Text("m".into()));
        assert!(rt.state.marker_draft.is_some());
        press(&mut rt, Key::Escape);
        assert_eq!(rt.state.engine.status().pending_in_ms, Some(51_000));
        press(&mut rt, Key::Escape);
        assert!(rt.state.engine.status().pending_in_ms.is_none());
    }

    #[test]
    fn source_filters_hide_empty_rows_keep_exact_times_and_restore_shortcuts() {
        let mut project = test_project("filtered", 90_000);
        project.chat = vec![chat("early", 500, "Hi"), chat("reaction", 12_580, "Duck!")];
        project.transcript = vec![TranscriptSpan {
            id: "speech".into(),
            start_ms: 12_100,
            end_ms: 13_000,
            text: "duck".into(),
            words: vec![Word {
                text: "duck".into(),
                start_ms: 12_230,
                end_ms: 12_810,
            }],
        }];
        let mut rt = runtime_with(Engine::new(project), 1480.0, 940.0);
        click(&mut rt, "filter-chat");
        settle(&mut rt);
        assert!(rt.find("source-transcript-header").is_none());
        assert!(rt.find("word-speech-0").is_none());
        click(&mut rt, "chat-reaction");
        assert_eq!(transport(&rt).position_ms, 12_580);
        press(&mut rt, Key::Text("i".into()));
        assert_eq!(rt.state.engine.status().pending_in_ms, Some(12_580));
        click(&mut rt, "filter-transcript");
        settle(&mut rt);
        assert!(rt.find("source-row-0").is_none());
        assert!(rt.find("source-chat-header").is_none());
        assert!(rt.find("chat-reaction").is_none());
        click(&mut rt, "word-speech-0");
        assert_eq!(transport(&rt).position_ms, 12_230);
        press(&mut rt, Key::Text("o".into()));
        assert_eq!(rt.state.snapshot.selection.unwrap().end_ms, 12_580);
        rt.state.search = TextEdit::new("duck");
        settle(&mut rt);
        click(&mut rt, "result-0");
        press(&mut rt, Key::Enter);
        assert_eq!(rt.state.snapshot.project.markers.len(), 1);
        click(&mut rt, "clear-search");
        settle(&mut rt);
        assert!(rt.find("word-speech-0").is_some());
        assert!(rt.find("chat-reaction").is_none());
    }

    #[test]
    fn narrow_range_bar_handles_hour_long_timecodes_and_zoom_hides_end_bookmarks() {
        let mut project = test_project("long", 8_000_000);
        project.markers.push(cliptit_core::Marker {
            id: "end".into(),
            start_ms: 8_000_000,
            end_ms: 8_000_000,
            label: "Goodbye".into(),
            color: None,
        });
        let mut rt = runtime_with(Engine::new(project), 1120.0, 760.0);
        rt.state
            .engine
            .execute_json(json!({"command":"select_range","start_ms":3_610_000,"end_ms":7_510_000}))
            .unwrap();
        settle(&mut rt);
        let bar = rect(&rt, "range-bar");
        for key in [
            "set-in",
            "set-out",
            "clear-range",
            "preview-range",
            "add-clip",
        ] {
            assert_inside_x(key, rect(&rt, key), bar);
        }
        assert!(rt.find("timeline-marker-end").is_some());
        rt.state
            .engine
            .execute_json(json!({"command":"set_zoom","start_ms":0,"end_ms":3000}))
            .unwrap();
        settle(&mut rt);
        assert!(rt.find("timeline-marker-end").is_none());
    }

    #[test]
    fn reverse_in_out_marks_the_selected_range() {
        let mut rt = runtime(1480.0, 940.0);
        rt.state.seek(60_000);
        rt.state.set_in();
        rt.state.seek(30_000);
        rt.state.mark_range();
        assert_eq!(
            rt.state.snapshot.selection,
            Some(cliptit_core::TimeRange {
                start_ms: 30_000,
                end_ms: 60_000
            })
        );
    }

    struct TempDir(std::path::PathBuf);
    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "cliptit-ui-{name}-{}-{}",
                std::process::id(),
                cliptit_core::RECOVERY_FORMAT_VERSION
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn recovering_demo(dir: &TempDir) -> Engine {
        let engine = Engine::demo();
        engine.enable_recovery(dir.0.join("recovery")).unwrap();
        engine
    }
    fn add_marker(rt: &mut Runtime<State>) {
        rt.update(|s, _| {
            s.dispatch(
                json!({"command":"add_marker","start_ms":1_000,"end_ms":2_000,"label":"Unsaved"}),
            )
        });
        rt.frame(0.016);
    }
    fn close_request(rt: &mut Runtime<State>) -> CloseResponse {
        let mut response = None;
        rt.update(|s, tx| response = Some(on_close_request(s, tx)));
        rt.frame(0.016);
        response.unwrap()
    }

    #[test]
    fn window_close_defers_only_for_unsaved_work_and_cancel_keeps_it() {
        let mut rt = runtime(1480.0, 940.0);
        assert_eq!(close_request(&mut rt), CloseResponse::Close);
        assert!(rt.find("unsaved-badge").is_none());

        add_marker(&mut rt);
        assert!(rt.find("unsaved-badge").is_some());
        assert_eq!(close_request(&mut rt), CloseResponse::Defer);
        assert!(matches!(
            rt.state.confirm,
            Some(Confirm::Quit {
                unsaved: true,
                active_jobs: 0
            })
        ));
        assert!(rt.find("confirm-dialog").is_some());
        // Editor shortcuts stay blocked while the decision is open.
        let markers = rt.state.engine.snapshot().project.markers.len();
        rt.key(KeyEvent {
            key: Key::Text("m".into()),
            mods: Mods::default(),
        });
        rt.frame(0.016);
        assert_eq!(rt.state.engine.snapshot().project.markers.len(), markers);
        assert!(rt.state.confirm.is_some());
        click(&mut rt, "confirm-cancel");
        assert!(rt.state.confirm.is_none());
        assert!(rt.state.engine.status().dirty);
        assert!(!rt.state.discard_on_quit);
    }

    #[test]
    fn quit_without_saving_discards_recovery_and_save_and_quit_writes_the_file() {
        let dir = TempDir::new("quit");
        let mut rt = runtime_with(recovering_demo(&dir), 1480.0, 940.0);
        add_marker(&mut rt);
        rt.state.engine.flush_recovery().unwrap();
        let snapshot = std::path::PathBuf::from(rt.state.engine.recovery_status().path.unwrap());
        assert!(snapshot.is_file());
        assert_eq!(close_request(&mut rt), CloseResponse::Defer);
        click(&mut rt, "confirm-discard");
        assert!(rt.state.discard_on_quit && rt.state.confirm.is_none());
        rt.update(on_quit);
        assert!(!snapshot.exists());

        let mut rt = runtime(1480.0, 940.0);
        let path = dir.0.join("saved.cliptit.json");
        rt.state
            .dispatch(json!({"command":"save_project","path":path}));
        add_marker(&mut rt);
        assert_eq!(close_request(&mut rt), CloseResponse::Defer);
        click(&mut rt, "confirm-save");
        assert!(rt.state.confirm.is_none());
        assert!(!rt.state.engine.status().dirty);
        assert_eq!(
            Project::load(&path).unwrap().markers.len(),
            rt.state.snapshot.project.markers.len()
        );
    }

    #[test]
    fn quit_request_without_a_project_path_opens_save_as() {
        let mut rt = runtime(1480.0, 940.0);
        add_marker(&mut rt);
        let mut response = None;
        rt.update(|s, tx| response = Some(on_quit_request(s, QuitReason::User, tx)));
        rt.frame(0.016);
        assert_eq!(response, Some(QuitResponse::Defer));
        click(&mut rt, "confirm-save");
        assert!(rt.state.dialog == Some(Dialog::Import));
        assert_eq!(rt.state.import_action, "Save project");
        assert!(rt.state.engine.status().dirty);
        // A system shutdown is not blocked. The work stays in recovery instead.
        let mut response = None;
        rt.update(|s, tx| response = Some(on_quit_request(s, QuitReason::SessionEnd, tx)));
        assert_eq!(response, Some(QuitResponse::Quit));
    }

    #[test]
    fn replacing_unsaved_work_asks_first_and_retries_with_an_explicit_policy() {
        let mut rt = runtime(1480.0, 940.0);
        add_marker(&mut rt);
        let before = rt.state.engine.snapshot().project;
        let replacement = test_project("replacement", 5_000);
        rt.update(|s, _| s.dispatch(json!({"command":"import_project","project":replacement})));
        rt.frame(0.016);
        assert!(rt.state.error.is_none());
        assert!(matches!(
            rt.state.confirm,
            Some(Confirm::Replace { unsaved: true, .. })
        ));
        assert_eq!(rt.state.engine.snapshot().project, before);
        click(&mut rt, "confirm-cancel");
        assert_eq!(rt.state.engine.snapshot().project, before);

        rt.update(|s, _| {
            s.dispatch(
                json!({"command":"import_project","project":test_project("replacement", 5_000)}),
            )
        });
        rt.frame(0.016);
        click(&mut rt, "confirm-discard");
        assert!(rt.state.confirm.is_none());
        assert_eq!(rt.state.engine.snapshot().project.id, "replacement");
        assert_eq!(
            with_discard(json!({"command":"start_job","request":{"operation":"probe_media"}}))["request"]
                ["discard_unsaved"],
            true
        );
    }

    #[test]
    fn startup_offers_recovery_from_a_crashed_session() {
        let dir = TempDir::new("startup");
        let crashed = recovering_demo(&dir);
        crashed
            .execute_json(
                json!({"command":"add_marker","start_ms":4_321,"end_ms":5_432,"label":"Crash"}),
            )
            .unwrap();
        crashed.flush_recovery().unwrap();
        drop(crashed);

        // Dropping an in-process fixture is not an OS crash. Its background
        // writer can still own the old session briefly; wait for that owner.
        let next = recovering_demo(&dir);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while next
            .recovery_entries()
            .unwrap()
            .iter()
            .any(|entry| entry.owner_active)
        {
            assert!(
                std::time::Instant::now() < deadline,
                "old session still active"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut rt = runtime_with(next, 1480.0, 940.0);
        assert!(matches!(&rt.state.confirm, Some(Confirm::Recover(entries)) if entries.len() == 1));
        assert!(rt.find("recover-0").is_some());
        click(&mut rt, "recover-0");
        assert!(rt.state.confirm.is_none(), "{:?}", rt.state.error);
        let snapshot = rt.state.engine.snapshot();
        assert!(snapshot.dirty);
        assert!(
            snapshot
                .project
                .markers
                .iter()
                .any(|marker| (marker.start_ms, marker.end_ms) == (4_321, 5_432))
        );
        rt.frame(0.016);
        assert!(rt.find("unsaved-badge").is_some());
        assert!(rt.state.engine.recovery_entries().unwrap().is_empty());
    }

    /// An engine whose setup check runs a shell fixture instead of the Python doctor.
    #[cfg(unix)]
    fn setup_engine(dir: &TempDir, script: &str) -> Engine {
        let path = dir.0.join("doctor.sh");
        std::fs::write(&path, script).unwrap();
        Engine::demo().with_helper_config(cliptit_core::HelperConfig {
            python_program: "/bin/sh".into(),
            script_path: path,
            native_asr_program: dir.0.join("missing-native-asr"),
            ..cliptit_core::HelperConfig::default()
        })
    }
    #[cfg(unix)]
    fn wait_for_setup_check(rt: &mut Runtime<State>) {
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        while rt.state.setup_check.is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "setup check did not finish"
            );
            std::thread::sleep(Duration::from_millis(10));
            rt.frame(0.016);
        }
    }
    #[cfg(unix)]
    fn wait_for_file(path: &std::path::Path) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !path.exists() {
            assert!(std::time::Instant::now() < deadline, "{path:?} missing");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    #[cfg(unix)]
    fn process_alive(pid: &str) -> bool {
        std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", pid])
            .output()
            .is_ok_and(|output| {
                let stat = String::from_utf8_lossy(&output.stdout);
                output.status.success() && !stat.trim().is_empty() && !stat.trim().starts_with('Z')
            })
    }
    #[cfg(unix)]
    fn assert_processes_stop(dir: &TempDir) {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        for name in ["helper.pid", "child.pid"] {
            let pid = std::fs::read_to_string(dir.0.join(name)).unwrap();
            let pid = pid.trim();
            while process_alive(pid) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "{name} {pid} is still running"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
    fn has_text(rt: &Runtime<State>, needle: &str) -> bool {
        rt.elements()
            .into_iter()
            .any(|element| element.text.is_some_and(|text| text.contains(needle)))
    }
    #[cfg(unix)]
    const HANGING_DOCTOR: &str = "d=$(dirname \"$0\")\nsleep 30 &\necho $! > \"$d/child.pid\"\necho $$ > \"$d/helper.pid\"\n: > \"$d/ready\"\nsleep 30\n";

    #[cfg(unix)]
    #[test]
    fn slow_setup_check_runs_once_off_the_ui_thread_and_keeps_a_closed_dialog_closed() {
        let dir = TempDir::new("setup-slow");
        let engine = setup_engine(
            &dir,
            "echo run >> \"$(dirname \"$0\")/runs\"\nsleep 1\nprintf '%s\\n' '{\"format_version\":1,\"python\":{\"version\":\"3.12.9\"},\"features\":{\"local_media\":{\"ready\":true,\"missing\":[]}}}'\n",
        );
        let mut rt = runtime_with(engine, 1480.0, 940.0);
        click(&mut rt, "settings");
        let started = std::time::Instant::now();
        click(&mut rt, "check-setup");
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "the settings button waited for the helper"
        );
        assert!(rt.state.dialog == Some(Dialog::Setup));
        assert!(element_text(&rt, "setup-status").starts_with("Checking local setup"));

        // A second request while the first runs adds no helper work.
        click(&mut rt, "setup-back");
        assert!(has_text(&rt, "Checking local setup..."));
        click(&mut rt, "check-setup");
        assert!(rt.state.dialog == Some(Dialog::Setup));

        // The editor still renders and takes timeline input while the check runs.
        click(&mut rt, "close-dialog");
        assert!(rt.state.dialog.is_none());
        click(&mut rt, "timeline-waveform");
        let middle = rt.state.snapshot.project.duration_ms / 2;
        assert!(
            rt.state
                .engine
                .snapshot()
                .transport
                .position_ms
                .abs_diff(middle)
                < 1_000
        );
        let before = rt.state.snapshot.transport.position_ms;
        rt.key(KeyEvent {
            key: Key::Right,
            mods: Mods::default(),
        });
        rt.frame(0.016);
        assert!(rt.state.snapshot.transport.position_ms > before);
        assert!(
            rt.state.setup_check.is_some(),
            "the fixture finished too early"
        );

        wait_for_setup_check(&mut rt);
        assert!(
            rt.state.dialog.is_none(),
            "a result must not reopen the dialog"
        );
        assert!(rt.state.error.is_none());
        let runs = std::fs::read_to_string(dir.0.join("runs")).unwrap();
        assert_eq!(runs.lines().count(), 1);

        click(&mut rt, "settings");
        assert!(has_text(&rt, "Check local setup"));
        rt.update(|s, _| s.dialog = Some(Dialog::Setup));
        rt.frame(0.016);
        assert_eq!(element_text(&rt, "setup-status"), "Python 3.12.9");
        assert!(has_text(&rt, "Local video import: Dependencies installed"));
    }

    #[cfg(unix)]
    #[test]
    fn failed_setup_check_reports_the_core_error_in_the_open_dialog() {
        let dir = TempDir::new("setup-error");
        let engine = setup_engine(&dir, "sleep 0.2\necho 'doctor is broken' >&2\nexit 3\n");
        let api_error = engine
            .execute_json(json!({"command":"check_setup"}))
            .unwrap_err()
            .to_string();
        let mut rt = runtime_with(engine, 1480.0, 940.0);
        click(&mut rt, "settings");
        click(&mut rt, "check-setup");
        assert!(element_text(&rt, "setup-status").starts_with("Checking local setup"));
        wait_for_setup_check(&mut rt);
        rt.frame(0.016);
        assert!(rt.state.dialog == Some(Dialog::Setup));
        assert_eq!(rt.state.error.as_deref(), Some(api_error.as_str()));
        assert!(api_error.contains("doctor is broken"), "{api_error}");
        assert!(element_text(&rt, "setup-status").starts_with("No setup report"));
        assert!(has_text(&rt, "doctor is broken"));
    }

    #[cfg(unix)]
    #[test]
    fn quitting_or_dropping_the_window_stops_a_running_setup_helper_group() {
        let dir = TempDir::new("setup-quit");
        let mut rt = runtime_with(setup_engine(&dir, HANGING_DOCTOR), 1480.0, 940.0);
        click(&mut rt, "settings");
        click(&mut rt, "check-setup");
        wait_for_file(&dir.0.join("ready"));
        let started = std::time::Instant::now();
        rt.update(on_quit);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(rt.state.setup_check.is_none());
        assert_processes_stop(&dir);

        for name in ["ready", "helper.pid", "child.pid"] {
            std::fs::remove_file(dir.0.join(name)).unwrap();
        }
        let mut rt = runtime_with(setup_engine(&dir, HANGING_DOCTOR), 1480.0, 940.0);
        click(&mut rt, "settings");
        click(&mut rt, "check-setup");
        wait_for_file(&dir.0.join("ready"));
        let started = std::time::Instant::now();
        drop(rt);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_processes_stop(&dir);
    }

    fn assert_inside_x(name: &str, child: [f32; 4], container: [f32; 4]) {
        assert!(
            child[0] >= container[0] - 0.5
                && child[0] + child[2] <= container[0] + container[2] + 0.5,
            "{name} {child:?} overflows container horizontally {container:?}"
        );
    }

    fn assert_inside_window(name: &str, box_rect: [f32; 4], width: f32, height: f32) {
        assert!(
            box_rect[0] >= -0.5
                && box_rect[1] >= -0.5
                && box_rect[0] + box_rect[2] <= width + 0.5
                && box_rect[1] + box_rect[3] <= height + 0.5,
            "{name} {box_rect:?} overflows window ({width}x{height})"
        );
    }

    fn sample_python_315_report() -> Value {
        json!({
            "format_version": 1,
            "python": {
                "executable": "/Users/streamer/very/long/path/without/spaces/to/python3.15/bin/python3",
                "version": "3.15.0"
            },
            "programs": {"ffmpeg": "/opt/homebrew/bin/ffmpeg", "ffprobe": "/opt/homebrew/bin/ffprobe"},
            "packages": {},
            "features": {
                "local_media": {"ready": true, "missing": []},
                "waveform": {"ready": true, "missing": []},
                "vod_download": {"ready": false, "missing": ["yt_dlp"]},
                "replay_chat": {"ready": false, "missing": ["yt_dlp", "chat_downloader"]},
                "native_transcription": {"ready": true, "missing": []},
                "parakeet_python": {"ready": false, "missing": ["nemo", "torch", "torchaudio"]},
                "cohere_python": {"ready": false, "missing": ["transformers", "torch"]},
                "yamnet": {"ready": false, "missing": ["tensorflow", "tensorflow_hub", "numpy", "pkg_resources"]}
            },
            "installer": {
                "groups": ["tools", "python", "downloads", "yamnet", "parakeet", "cohere"],
                "selected_python": "/Users/streamer/very/long/path/without/spaces/to/python3.15/bin/python3",
                "python_supported": false,
                "environment": {"path": "/tmp/env/venv", "python": "/tmp/env/venv/bin/python", "exists": false, "active": false},
                "python312": null,
                "package_managers": {"uv": "/opt/homebrew/bin/uv", "brew": "/opt/homebrew/bin/brew", "winget": null},
                "recommendation": "Python 3.15.0 is not the tested version. Install the \"python\" group (or a package group) to create and select a managed Python 3.12 environment."
            }
        })
    }

    #[test]
    fn setup_dialog_wraps_long_text_fits_window_and_scrolls_on_short_windows() {
        let mut rt = runtime(1120.0, 760.0);
        rt.update(|s, _| {
            s.dialog = Some(Dialog::Setup);
            s.setup_report = Some(sample_python_315_report());
            s.error = Some(
                "Install failed with a very long diagnostic path /Users/streamer/Library/ApplicationSupport/cliptit-studio/managed-env/venv/lib/python3.12/site-packages/tensorflow_hub/error.log and extra explanation text."
                    .into(),
            );
        });
        rt.frame(0.016);

        let dialog = rect(&rt, "dialog");
        assert_inside_window("setup dialog", dialog, 1120.0, 760.0);
        for key in [
            "setup-status",
            "setup-python-path",
            "setup-recommendation",
            "setup-feature-yamnet",
            "setup-instructions",
            "install-scope-downloads",
            "dialog-error",
        ] {
            assert_inside_x(key, rect(&rt, key), dialog);
        }
        let instructions = rect(&rt, "setup-instructions");
        assert!(
            instructions[3] > 28.0,
            "long setup instruction should wrap onto multiple lines: {instructions:?}"
        );
        // Recovery controls appear before optional ML extras when Python is unsupported.
        let tools_y = rect(&rt, "install-row-tools")[1];
        let python_y = rect(&rt, "install-row-python")[1];
        let downloads_y = rect(&rt, "install-row-downloads")[1];
        assert!(tools_y < python_y && python_y < downloads_y);

        // Short and narrow window keeps the dialog inside bounds, scrolls its body,
        // and leaves Close and footer buttons reachable.
        let mut short_rt = runtime(680.0, 440.0);
        short_rt.update(|s, _| {
            s.dialog = Some(Dialog::Setup);
            s.setup_report = Some(sample_python_315_report());
        });
        short_rt.frame(0.016);
        let short_dialog = rect(&short_rt, "dialog");
        assert_inside_window("short setup dialog", short_dialog, 680.0, 440.0);
        assert_inside_window(
            "short close button",
            rect(&short_rt, "close-dialog"),
            680.0,
            440.0,
        );
        assert_inside_window(
            "short back button",
            rect(&short_rt, "setup-back"),
            680.0,
            440.0,
        );
        assert_inside_window(
            "short recheck button",
            rect(&short_rt, "setup-recheck"),
            680.0,
            440.0,
        );

        let body = rect(&short_rt, "dialog-body");
        let (x, y) = (body[0] + body[2] * 0.5, body[1] + body[3] * 0.5);
        short_rt.pointer_move(x, y);
        short_rt.wheel_event(rune::WheelEvent::new(0.0, -320.0).at(x, y));
        settle(&mut short_rt);
        assert!(
            short_rt.scroll_offset_f64("dialog-body").unwrap().1 > 0.0,
            "short setup dialog body must scroll"
        );
        click(&mut short_rt, "setup-back");
        assert!(short_rt.state.dialog == Some(Dialog::Settings));
    }

    #[test]
    fn settings_import_and_confirm_dialogs_wrap_long_text_on_small_windows() {
        // Settings dialog on a compact window with a long unbroken settings path.
        let mut rt = runtime(680.0, 420.0);
        rt.update(|s, _| {
            s.settings_path = PathBuf::from(
                "/Users/streamer/Documents/Archive/Projects/very_long_directory_without_spaces/cliptit-studio/settings.json",
            );
            s.dialog = Some(Dialog::Settings);
        });
        rt.frame(0.016);
        let dialog = rect(&rt, "dialog");
        assert_inside_window("settings dialog", dialog, 680.0, 420.0);
        assert_inside_x(
            "settings api description",
            rect(&rt, "settings-api-description"),
            dialog,
        );
        assert!(
            rect(&rt, "settings-api-description")[3] > 28.0,
            "settings description should wrap"
        );
        assert_inside_x("settings path", rect(&rt, "settings-path"), dialog);
        assert_inside_window("settings close", rect(&rt, "close-dialog"), 680.0, 420.0);
        assert_inside_window(
            "settings check-setup",
            rect(&rt, "check-setup"),
            680.0,
            420.0,
        );

        // Import dialog (Transcribe) on a compact window keeps help text wrapped and Run action reachable.
        rt.update(|s, _| {
            s.dialog = Some(Dialog::Import);
            s.import_action = "Transcribe";
        });
        rt.frame(0.016);
        let import_dialog = rect(&rt, "dialog");
        assert_inside_window("import dialog", import_dialog, 680.0, 420.0);
        let import_help = rect(&rt, "import-help-text");
        assert_inside_x("import help text", import_help, import_dialog);
        assert!(
            import_help[3] > 22.0,
            "import help text should wrap: {import_help:?}"
        );
        assert_inside_window("import run button", rect(&rt, "run-import"), 680.0, 420.0);
        click(&mut rt, "close-dialog");
        assert!(rt.state.dialog.is_none());

        // Confirm Replace modal wraps a long unbroken project path and keeps Cancel clickable.
        let save_dir = TempDir::new("confirm-wrap");
        let long_dir = save_dir
            .0
            .join("LongDirectoryNameWithoutAnySpacesAtAll_ExtraSegmentForWrapVerification");
        std::fs::create_dir_all(&long_dir).unwrap();
        let long_project_path = long_dir
            .join("very_long_unbroken_filename_for_replacement_dialog_wrap_check.cliptit.json");
        rt.update(|s, _| {
            assert!(
                s.try_dispatch(json!({"command":"save_project","path":long_project_path})),
                "{:?}",
                s.error
            );
            s.confirm = Some(Confirm::Replace {
                command: json!({"command":"new_project"}),
                unsaved: true,
                active_jobs: 1,
            });
        });
        rt.frame(0.016);
        let confirm_box = rect(&rt, "confirm-dialog");
        assert_inside_window("confirm replace dialog", confirm_box, 680.0, 420.0);
        let save_hint = rect(&rt, "confirm-save-hint");
        assert_inside_x("confirm save hint", save_hint, confirm_box);
        assert!(
            save_hint[3] > 22.0,
            "long save hint should wrap: {save_hint:?}"
        );
        assert_inside_window("confirm cancel", rect(&rt, "confirm-cancel"), 680.0, 420.0);
        click(&mut rt, "confirm-cancel");
        assert!(rt.state.confirm.is_none());

        // Confirm Recover modal wraps long recovery paths/errors and keeps Later reachable.
        rt.update(|s, _| {
            s.confirm = Some(Confirm::Recover(vec![RecoveryEntry {
                session_id: "s1".into(),
                path: "/tmp/recovery/s1.json".into(),
                owner_active: false,
                written_at_ms: 0,
                project_revision: 1,
                project_path: Some(
                    "/Users/streamer/Recordings/2026/super_long_path_without_spaces/session.cliptit.json"
                        .into(),
                ),
                title: "VeryLongStreamTitleWithoutSpacesForRecoveryWrapRegressionCheck".into(),
                source_id: "p1".into(),
                is_demo: false,
                artifacts: Vec::new(),
                error: Some(
                    "Unreadable snapshot because /Users/streamer/Library/Caches/cliptit/recovery/very_long_snapshot_name.json was truncated"
                        .into(),
                ),
            }]));
        });
        rt.frame(0.016);
        let recover_box = rect(&rt, "confirm-dialog");
        assert_inside_window("confirm recover dialog", recover_box, 680.0, 420.0);
        assert_inside_x(
            "recovery detail",
            rect(&rt, "recovery-detail-0"),
            recover_box,
        );
        assert!(rect(&rt, "recovery-detail-0")[3] > 24.0);
        click(&mut rt, "recover-later");
        assert!(rt.state.confirm.is_none());
    }

    #[test]
    fn constrained_workspace_panels_keep_long_text_inside_bounds() {
        let mut rt = runtime(1120.0, 760.0);
        let mut project = test_project("narrow-panels", 60_000);
        project.title = "Very Long Stream Title That Must Truncate Cleanly In The Top Bar Without Pushing Controls Off Screen".into();
        project.chat = vec![chat("long-hit", 1_000, "needle ".repeat(35).trim())];
        rt.update(|s, _| {
            s.dispatch(json!({"command":"import_project","project":project}));
            s.dispatch(json!({
                "command": "add_marker",
                "start_ms": 1_000,
                "end_ms": 5_000,
                "label": "Very long clip candidate label that must stay inside the narrow inspector"
            }));
            s.error = Some(
                "A very long error status message in the footer bar that must truncate cleanly before the keyboard shortcuts"
                    .into(),
            );
            s.search = TextEdit::new("needle");
        });
        settle(&mut rt);

        assert_inside_window(
            "topbar settings button",
            rect(&rt, "settings"),
            1120.0,
            760.0,
        );
        assert_inside_window(
            "status bar text",
            rect(&rt, "status-bar-text"),
            1120.0,
            760.0,
        );

        let inspector_rect = rect(&rt, "inspector");
        let marker_id = rt.state.snapshot.project.markers[0].id.clone();
        assert_inside_x(
            "inspector marker label",
            rect(&rt, &format!("marker-label-{marker_id}")),
            inspector_rect,
        );
        assert_inside_x(
            "inspector marker delete button",
            rect(&rt, &format!("delete-{marker_id}")),
            inspector_rect,
        );

        let source_rect = rect(&rt, "source-panel");
        let result_text = rect(&rt, "result-text-0");
        assert_inside_x("search result text", result_text, source_rect);
        assert!(
            result_text[3] > 28.0,
            "long search result text should wrap: {result_text:?}"
        );

        // Verify narrow 208px inspector wraps long job errors and diagnostic lines.
        let mut state = State::from_boot(Boot {
            engine: Engine::demo(),
            server: None,
            settings_path: PathBuf::from("unused-narrow-inspector-test.json"),
            startup_error: None,
        });
        state.snapshot.jobs = serde_json::from_value(json!([
            {
                "id": "job1",
                "source_id": "narrow-panels",
                "operation": "download_vod",
                "status": "failed",
                "started_at_ms": 0,
                "finished_at_ms": 100,
                "diagnostics": "yt-dlp failed while probing https://www.youtube.com/watch?v=very_long_unbroken_url_segment_1234567890",
                "error": {
                    "code": "job_failed",
                    "message": "Failed to download VOD because yt_dlp is missing in the selected Python environment and cannot parse the stream manifest."
                },
                "artifact_path": null
            }
        ]))
        .unwrap();
        let mut insp_rt = Runtime::new(
            state,
            |s, _| workspace::inspector(s, 208.0, 600.0),
            (208.0, 600.0),
            Env::new(true, 1.0),
        );
        insp_rt.frame(0.0);
        let narrow_inspector = rect(&insp_rt, "inspector");
        let job_msg = rect(&insp_rt, "job-message-job1");
        let job_detail = rect(&insp_rt, "job-detail-job1");
        assert_inside_x("inspector job message", job_msg, narrow_inspector);
        assert_inside_x("inspector job detail", job_detail, narrow_inspector);
        assert!(
            job_msg[3] > 28.0,
            "inspector job message should wrap: {job_msg:?}"
        );
        assert!(
            job_detail[3] > 24.0,
            "inspector job detail should wrap: {job_detail:?}"
        );
    }

    #[cfg(unix)]
    struct InstallFixture {
        dir: TempDir,
    }

    #[cfg(unix)]
    impl InstallFixture {
        fn new(name: &str, with_base_python: bool, with_brew: bool) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let dir = TempDir::new(name);
            let root = &dir.0;
            std::fs::create_dir_all(root.join("bin")).unwrap();
            std::fs::create_dir_all(root.join("helpers")).unwrap();
            std::fs::write(root.join("helpers/pyproject.toml"), "[project]\n").unwrap();
            std::fs::write(root.join("helpers/cliptit_helper.py"), "").unwrap();

            let write_script = |rel: &str, body: &str| {
                let path = root.join(rel);
                let body = body.replace("ROOT", root.to_str().unwrap());
                std::fs::write(&path, body).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            };

            let report_315 = r#"{"format_version":1,"python":{"executable":"ROOT/bin/python3","version":"3.15.0"},"programs":{"ffmpeg":null,"ffprobe":null},"packages":{},"features":{"local_media":{"ready":false,"missing":["ffmpeg"]},"waveform":{"ready":false,"missing":["ffmpeg"]},"vod_download":{"ready":false,"missing":["yt_dlp"]},"replay_chat":{"ready":false,"missing":["yt_dlp","chat_downloader"]},"native_transcription":{"ready":true,"missing":[]},"parakeet_python":{"ready":false,"missing":["nemo"]},"cohere_python":{"ready":false,"missing":["transformers"]},"yamnet":{"ready":false,"missing":["tensorflow"]}}}"#;
            let report_312 = r#"{"format_version":1,"python":{"executable":"ROOT/env/venv/bin/python","version":"3.12.11"},"programs":{"ffmpeg":"ROOT/bin/ffmpeg","ffprobe":"ROOT/bin/ffprobe"},"packages":{"yt_dlp":true,"chat_downloader":true},"features":{"local_media":{"ready":true,"missing":[]},"waveform":{"ready":true,"missing":[]},"vod_download":{"ready":true,"missing":[]},"replay_chat":{"ready":true,"missing":[]},"native_transcription":{"ready":true,"missing":[]},"parakeet_python":{"ready":false,"missing":["nemo"]},"cohere_python":{"ready":false,"missing":["transformers"]},"yamnet":{"ready":false,"missing":["tensorflow"]}}}"#;

            write_script(
                "bin/python3",
                &format!(
                    "#!/bin/sh\ncase \"$1\" in\n  -I) echo 3.15.0 ;;\n  *) printf '%s\\n' '{report_315}' ;;\nesac\n"
                ),
            );
            write_script(
                "venv-python",
                &format!(
                    "#!/bin/sh\necho \"venv $*\" >> \"ROOT/log\"\ncase \"$1\" in\n  -I) echo 3.12.11 ;;\n  -m)\n    if [ -f \"ROOT/pip-slow\" ]; then sleep 0.6; fi\n    if [ -f \"ROOT/pip-fails\" ]; then echo \"ERROR: No matching distribution found for fake-pkg\" >&2; exit 1; fi\n    if [ -f \"ROOT/pip-hangs\" ]; then\n      sleep 30 &\n      echo $! > \"ROOT/child.pid\"\n      echo $$ > \"ROOT/helper.pid\"\n      : > \"ROOT/ready\"\n      sleep 30\n    fi\n    echo \"Installed fake extra\" ;;\n  *) printf '%s\\n' '{report_312}' ;;\nesac\n"
                ),
            );
            if with_base_python {
                write_script(
                    "bin/python3.12",
                    "#!/bin/sh\necho \"base $*\" >> \"ROOT/log\"\ncase \"$1\" in\n  -I) echo 3.12.11 ;;\n  -m) mkdir -p \"$3/bin\" && cp \"ROOT/venv-python\" \"$3/bin/python\" && chmod 755 \"$3/bin/python\" ;;\n  *) exit 2 ;;\nesac\n",
                );
            }
            if with_brew {
                write_script("bin/brew", "#!/bin/sh\necho \"brew $*\" >> \"ROOT/log\"\n");
            }
            Self { dir }
        }

        fn engine(&self) -> Engine {
            Engine::demo().with_helper_config(cliptit_core::HelperConfig {
                python_program: self.dir.0.join("bin/python3"),
                script_path: self.dir.0.join("helpers/cliptit_helper.py"),
                native_asr_program: self.dir.0.join("missing-native-asr"),
                work_dir: self.dir.0.join("jobs"),
                managed_env_dir: self.dir.0.join("env"),
                search_dirs: vec![self.dir.0.join("bin")],
            })
        }
    }

    #[cfg(unix)]
    fn wait_for_dependency_install(rt: &mut Runtime<State>) {
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        while rt.state.dependency_install.is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "dependency install did not finish"
            );
            std::thread::sleep(Duration::from_millis(10));
            rt.frame(0.016);
        }
    }

    #[cfg(unix)]
    #[test]
    fn explicit_dependency_install_runs_async_prevents_duplicates_and_refreshes_report() {
        let fixture = InstallFixture::new("ui-install-ok", true, false);
        std::fs::write(fixture.dir.0.join("pip-slow"), "").unwrap();
        let mut rt = runtime_with(fixture.engine(), 1480.0, 940.0);

        // Nothing runs on startup.
        assert!(rt.state.setup_check.is_none());
        assert!(rt.state.dependency_install.is_none());
        assert!(!fixture.dir.0.join("log").exists());

        click(&mut rt, "settings");
        click(&mut rt, "check-setup");
        wait_for_setup_check(&mut rt);
        rt.frame(0.016);
        assert_eq!(element_text(&rt, "setup-status"), "Python 3.15.0");
        assert!(rt.find("setup-recommendation").is_some());
        assert!(rt.find("install-tools").is_some());
        assert!(rt.find("install-python").is_some());

        let started = std::time::Instant::now();
        click(&mut rt, "install-downloads");
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "install button must not block the UI thread"
        );
        assert!(rt.state.dependency_install.is_some());
        assert!(element_text(&rt, "install-status").starts_with("Installing Download tools"));
        assert!(element_disabled(&rt, "install-downloads"));
        assert!(element_disabled(&rt, "install-yamnet"));
        assert!(element_disabled(&rt, "setup-recheck"));

        // Duplicate clicks while running do not start a second install.
        click(&mut rt, "install-yamnet");
        assert_eq!(
            rt.state.dependency_install.as_ref().unwrap().feature,
            "downloads"
        );

        // Closing the dialog keeps the editor responsive and does not reopen on completion.
        click(&mut rt, "close-dialog");
        assert!(rt.state.dialog.is_none());
        click(&mut rt, "timeline-waveform");
        wait_for_dependency_install(&mut rt);
        assert!(rt.state.dialog.is_none());
        assert!(rt.state.error.is_none());

        rt.update(|s, _| s.dialog = Some(Dialog::Setup));
        rt.frame(0.016);
        assert_eq!(element_text(&rt, "setup-status"), "Python 3.12.11");
        assert!(has_text(
            &rt,
            "YouTube / Twitch VOD: Dependencies installed"
        ));
        assert!(has_text(&rt, "Replay chat: Dependencies installed"));
        assert!(element_text(&rt, "install-status").contains("Installed Download tools"));
    }

    #[cfg(unix)]
    #[test]
    fn incomplete_and_failed_dependency_installs_show_manual_steps_and_errors() {
        // No base Python 3.12 and no package manager -> tools install returns status=incomplete.
        let incomplete_fixture = InstallFixture::new("ui-install-incomplete", false, false);
        let mut rt = runtime_with(incomplete_fixture.engine(), 1480.0, 940.0);
        rt.update(|s, _| s.dialog = Some(Dialog::Setup));
        rt.frame(0.016);
        click(&mut rt, "install-tools");
        wait_for_dependency_install(&mut rt);
        rt.frame(0.016);
        let status = element_text(&rt, "install-status");
        assert!(status.contains("incomplete"), "unexpected status: {status}");
        assert!(
            !status.starts_with("Installed"),
            "incomplete install must not claim success: {status}"
        );
        assert!(rt.find("install-manual-step-0").is_some());

        // Pip failure reports error and stays wrapped inside the dialog.
        let fail_fixture = InstallFixture::new("ui-install-fail", true, false);
        std::fs::write(fail_fixture.dir.0.join("pip-fails"), "").unwrap();
        let mut rt = runtime_with(fail_fixture.engine(), 1120.0, 760.0);
        rt.update(|s, _| s.dialog = Some(Dialog::Setup));
        rt.frame(0.016);
        click(&mut rt, "install-yamnet");
        wait_for_dependency_install(&mut rt);
        rt.frame(0.016);
        assert!(rt.state.error.is_some());
        assert!(has_text(&rt, "No matching distribution found"));
        assert_inside_x(
            "failed install error",
            rect(&rt, "dialog-error"),
            rect(&rt, "dialog"),
        );
    }

    #[test]
    fn completed_install_without_a_fresh_setup_report_clears_stale_readiness() {
        let mut rt = runtime_with(Engine::new(Project::default()), 1120.0, 760.0);
        let (sender, result) = mpsc::channel();
        sender.send(Ok(json!({"install":{"status":"complete"},"setup_check":{"status":"cancelled"},"features":{}}))).unwrap();
        rt.state.setup_report = Some(json!({"python":{"version":"old"}}));
        rt.state.dialog = Some(Dialog::Setup);
        rt.state.dependency_install = Some(DependencyInstall {
            feature: "python",
            title: "Python",
            cancel: Arc::new(AtomicBool::new(false)),
            cancelling: false,
            result,
            worker: None,
        });
        rt.update(|state, _| assert!(state.poll_dependency_install()));
        rt.frame(0.016);
        assert!(rt.state.setup_report.is_none());
        assert!(element_text(&rt, "install-status").contains("Installed Python"));
        assert!(element_text(&rt, "install-status").contains("Re-check setup"));
    }

    #[test]
    fn cancel_request_preserves_a_worker_failure_and_uses_the_confirmed_outcome() {
        for (outcome, cancelling) in [("failed", true), ("cancelled", false)] {
            let mut rt = runtime_with(Engine::new(Project::default()), 1120.0, 760.0);
            let (sender, result) = mpsc::channel();
            let mut error =
                CoreError::new(cliptit_core::ErrorCode::JobFailed, "real package failure");
            error.details = Some(json!({"status": outcome}));
            sender.send(Err(error)).unwrap();
            rt.state.dialog = Some(Dialog::Setup);
            rt.state.dependency_install = Some(DependencyInstall {
                feature: "python",
                title: "Python",
                cancel: Arc::new(AtomicBool::new(cancelling)),
                cancelling,
                result,
                worker: None,
            });
            rt.update(|state, _| assert!(state.poll_dependency_install()));
            rt.frame(0.016);
            if outcome == "failed" {
                assert!(
                    rt.state
                        .error
                        .as_ref()
                        .unwrap()
                        .contains("real package failure")
                );
                assert!(has_text(&rt, "real package failure"));
            } else {
                assert!(rt.state.error.is_none());
                assert!(element_text(&rt, "install-status").contains("Cancelled"));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn cancelling_quitting_or_dropping_stops_a_hanging_dependency_install() {
        let fixture = InstallFixture::new("ui-install-cancel", true, false);
        std::fs::write(fixture.dir.0.join("pip-hangs"), "").unwrap();
        let mut rt = runtime_with(fixture.engine(), 1480.0, 940.0);
        rt.update(|s, _| s.dialog = Some(Dialog::Setup));
        rt.frame(0.016);
        click(&mut rt, "install-downloads");
        wait_for_file(&fixture.dir.0.join("ready"));
        click(&mut rt, "cancel-install");
        wait_for_dependency_install(&mut rt);
        rt.frame(0.016);
        assert_processes_stop(&fixture.dir);
        assert!(rt.state.error.is_none());
        assert!(element_text(&rt, "install-status").contains("Cancelled"));

        for name in ["ready", "helper.pid", "child.pid"] {
            std::fs::remove_file(fixture.dir.0.join(name)).unwrap();
        }
        click(&mut rt, "install-downloads");
        wait_for_file(&fixture.dir.0.join("ready"));
        let started = std::time::Instant::now();
        rt.update(on_quit);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(rt.state.dependency_install.is_none());
        assert_processes_stop(&fixture.dir);

        for name in ["ready", "helper.pid", "child.pid"] {
            std::fs::remove_file(fixture.dir.0.join(name)).unwrap();
        }
        let mut rt = runtime_with(fixture.engine(), 1480.0, 940.0);
        rt.update(|s, _| s.dialog = Some(Dialog::Setup));
        rt.frame(0.016);
        click(&mut rt, "install-downloads");
        wait_for_file(&fixture.dir.0.join("ready"));
        let started = std::time::Instant::now();
        drop(rt);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_processes_stop(&fixture.dir);
    }
}
