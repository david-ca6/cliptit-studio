mod dialogs;
mod source_table;
mod sources;
mod timeline;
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
    time::Duration,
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
fn mono(value: impl Into<String>, size: f32, color: &str) -> El {
    text(value)
        .font(TextStyle::new(size, 450.0).mono())
        .color(c(color))
}
fn button(
    key: impl Into<String>,
    title: &str,
    active: bool,
    action: impl Fn(&mut State) + 'static,
) -> El {
    el().key(key.into())
        .role("button")
        .label(title)
        .focusable(true)
        .h(28.0)
        .px(10.0)
        .center_y()
        .radius(4.0)
        .fill(c(if active { "#24413f" } else { SURFACE }))
        .border(1.0, c(if active { "#3f706c" } else { LINE }))
        .hover(c(INK).alpha(0.06))
        .press_scale(0.97)
        .on_press(action)
        .child(label(title, 11.0, if active { CYAN } else { INK }))
}
/// A button whose action can also issue window requests, such as quitting.
fn button_tx(
    key: impl Into<String>,
    title: &str,
    active: bool,
    action: impl Fn(&mut State, &mut Tx) + 'static,
) -> El {
    el().key(key.into())
        .role("button")
        .label(title)
        .focusable(true)
        .h(28.0)
        .px(10.0)
        .center_y()
        .radius(4.0)
        .fill(c(if active { "#24413f" } else { SURFACE }))
        .border(1.0, c(if active { "#3f706c" } else { LINE }))
        .hover(c(INK).alpha(0.06))
        .press_scale(0.97)
        .on_press(action)
        .child(label(title, 11.0, if active { CYAN } else { INK }))
}
fn divider() -> El {
    el().w_full().h(1.0).fill(c(LINE))
}
fn section(title: &str, detail: &str) -> El {
    row()
        .w_full()
        .h(34.0)
        .px(14.0)
        .center_y()
        .justify_between()
        .child(label(title, 10.0, MUTED).font(TextStyle::new(10.0, 600.0).tracking(1.2)))
        .child(mono(detail, 10.0, MUTED))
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
    Import,
    Settings,
    Setup,
}

/// A decision the user must make before the core runs a destructive action.
enum Confirm {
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

struct State {
    engine: Engine,
    snapshot: Snapshot,
    server: Option<ApiServer>,
    settings_path: PathBuf,
    saved_settings: cliptit_core::Settings,
    player: Option<Player>,
    player_path: Option<String>,
    last_seek_revision: u64,
    pending_seek: Option<u64>,
    waker: Option<Waker>,
    search: TextEdit,
    results: Vec<Value>,
    searched: String,
    search_page: sources::SearchPager,
    source_filter: &'static str,
    source_table: source_table::SourceTable,
    timeline_index: timeline::TimelineIndex,
    dialog: Option<Dialog>,
    input: TextEdit,
    model_path: TextEdit,
    allow_model_download: bool,
    setup_report: Option<Value>,
    setup_check: Option<SetupCheck>,
    import_action: &'static str,
    asr_model: &'static str,
    error: Option<String>,
    notice: String,
    last_follow_key: String,
    last_project: String,
    marker_in: Option<u64>,
    confirm: Option<Confirm>,
    /// The user chose to quit without saving. Do not keep recovery data.
    discard_on_quit: bool,
}

impl State {
    fn from_boot(boot: Boot) -> Self {
        let snapshot = boot.engine.snapshot();
        let source_table = source_table::SourceTable::new(&snapshot);
        let timeline_index = timeline::TimelineIndex::new(&snapshot);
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
            last_project: snapshot.project.id.clone(),
            engine: boot.engine,
            snapshot,
            server: boot.server,
            settings_path: boot.settings_path,
            player: None,
            player_path: None,
            last_seek_revision: u64::MAX,
            pending_seek: None,
            waker: None,
            search: TextEdit::new(""),
            results: Vec::new(),
            searched: String::new(),
            search_page: sources::SearchPager::default(),
            source_filter: "all",
            source_table,
            timeline_index,
            dialog: None,
            input: TextEdit::new(""),
            model_path: TextEdit::new(""),
            allow_model_download: false,
            setup_report: None,
            setup_check: None,
            import_action: "Local media",
            asr_model: "cohere-transcribe-2.0-nano",
            error,
            notice: "SOURCE WORKSPACE / All times are source-relative".into(),
            last_follow_key: String::new(),
            marker_in: None,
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
    /// Start the shared core setup check on a worker. A running check is reused.
    fn check_setup(&mut self) {
        self.dialog = Some(Dialog::Setup);
        if self.setup_check.is_some() {
            return;
        }
        self.setup_report = None;
        self.error = None;
        self.setup_check = Some(SetupCheck::start(self.engine.clone(), self.waker.clone()));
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
    fn refresh(&mut self) {
        let status = self.engine.status();
        if status.project_revision != self.snapshot.project_revision {
            self.snapshot = self.engine.snapshot();
        } else {
            self.snapshot.transport = status.transport;
            self.snapshot.timeline = status.timeline;
            self.snapshot.selection = status.selection;
            self.snapshot.settings = status.settings;
            self.snapshot.jobs = status.jobs;
            self.snapshot.revision = status.revision;
            self.snapshot.project_path = status.project_path;
            self.snapshot.dirty = status.dirty;
            self.snapshot.recovery = status.recovery;
        }
        if self.source_table.sync(&self.snapshot) {
            self.last_follow_key.clear();
        }
        self.timeline_index.sync(&self.snapshot);
    }
    fn seek(&mut self, position_ms: u64) {
        self.dispatch(json!({"command":"seek", "position_ms":position_ms.min(self.snapshot.project.duration_ms)}));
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
    fn mark(&mut self) {
        let now = self.snapshot.transport.position_ms;
        if let Some(start) = self.marker_in.take() {
            let (start, end) = (
                start.min(now),
                start.max(now).min(self.snapshot.project.duration_ms),
            );
            if start < end {
                self.dispatch(json!({"command":"select_range","start_ms":start,"end_ms":end}));
                self.dispatch(json!({"command":"add_marker", "start_ms":start, "end_ms":end, "label":"Clip candidate"}));
            }
        } else {
            let end = now
                .saturating_add(15_000)
                .min(self.snapshot.project.duration_ms);
            if end > now {
                self.dispatch(json!({"command":"add_marker", "start_ms":now,"end_ms":end,"label":"Clip candidate"}));
            }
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
    tx.wake_after(Duration::from_millis(if s.snapshot.transport.playing {
        33
    } else {
        120
    }));
    let previous_revision = s.snapshot.revision;
    let previous_time = s.snapshot.transport.position_ms;
    s.refresh();
    let mut changed = previous_revision != s.snapshot.revision
        || previous_time != s.snapshot.transport.position_ms;
    changed |= s.poll_setup_check();
    if s.last_project != s.snapshot.project.id {
        s.last_project = s.snapshot.project.id.clone();
        s.marker_in = None;
        s.searched.clear();
        s.last_follow_key.clear();
    }
    if s.player_path != s.snapshot.project.media_path {
        s.player_path = s.snapshot.project.media_path.clone();
        s.player = s.player_path.as_ref().map(Player::file);
        if let Some(player) = &s.player {
            player.set_muted(false);
            player.set_looping(false);
        }
        if let (Some(player), Some(wake)) = (&s.player, &s.waker) {
            player.set_waker(wake.clone());
        }
        s.last_seek_revision = u64::MAX;
        s.pending_seek = None;
        changed = true;
    }
    let external_clock = s.player.is_some();
    if s.snapshot.transport.external_clock != external_clock {
        s.dispatch(json!({"command":"set_transport_clock","external":external_clock}));
        changed = true;
    }
    if let Some(player) = &s.player {
        if let PlayerState::Failed(error) = player.state() {
            s.error = Some(format!("Video preview: {error}"));
            if s.snapshot.transport.playing {
                let _ = s.engine.execute_json(json!({"command":"pause"}));
            }
        } else {
            let new_seek = s.last_seek_revision != s.snapshot.transport.seek_revision;
            if new_seek {
                let target = s.snapshot.transport.position_ms;
                player.seek(target as f64 / 1000.0);
                s.last_seek_revision = s.snapshot.transport.seek_revision;
                s.pending_seek = Some(target);
            }
            if !new_seek
                && !player.is_seeking()
                && s.pending_seek.is_some_and(|target| {
                    ((player.time().max(0.0) * 1000.0) as u64).abs_diff(target) <= 150
                })
            {
                s.pending_seek = None;
            }
            player.set_rate(s.snapshot.transport.rate as f32);
            let ended = matches!(player.state(), PlayerState::Ended)
                && !new_seek
                && s.pending_seek.is_none();
            if ended && s.snapshot.transport.playing {
                let _ = s.engine.execute_json(json!({"command":"pause"}));
                let _=s.engine.execute_json(json!({"command":"sync_position","position_ms":s.snapshot.project.duration_ms,"seek_revision":s.snapshot.transport.seek_revision}));
            }
            if s.snapshot.transport.playing
                && !player.is_playing()
                && !ended
                && s.pending_seek.is_none()
            {
                player.play();
            }
            if !s.snapshot.transport.playing && player.is_playing() {
                player.pause();
            }
            if player.is_playing() && !player.is_seeking() && !new_seek && s.pending_seek.is_none()
            {
                let ms = (player.time().max(0.0) * 1000.0).round() as u64;
                let _ = s.engine.execute_json(json!({"command":"sync_position", "position_ms":ms.min(s.snapshot.project.duration_ms),"seek_revision":s.snapshot.transport.seek_revision}));
            }
        }
    }
    changed |= sources::sync_search(s, tx);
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
    if s.snapshot.settings.follow_playhead && s.search.text.trim().is_empty() {
        let time = s.snapshot.transport.position_ms;
        let active_word = s.source_table.active_word(time);
        let row_index = active_word
            .map(|word| word.row_index)
            .or_else(|| s.source_table.follow_index(time));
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
    if s.dialog.is_some() {
        return false;
    }
    if tx
        .focused()
        .is_some_and(|key| matches!(key, "source-search" | "import-input" | "model-path"))
    {
        return false;
    }
    match &event.key {
        Key::Text(value) if value == " " => s.dispatch(json!({"command":"toggle_play"})),
        Key::Left => s.seek(
            s.snapshot
                .transport
                .position_ms
                .saturating_sub(if event.mods.shift { 30_000 } else { 5_000 }),
        ),
        Key::Right => s.seek(
            s.snapshot
                .transport
                .position_ms
                .saturating_add(if event.mods.shift { 30_000 } else { 5_000 }),
        ),
        Key::Home => s.seek(0),
        Key::End => s.seek(s.snapshot.project.duration_ms),
        Key::Text(value) if value.eq_ignore_ascii_case("m") => s.mark(),
        Key::Text(value) if value.eq_ignore_ascii_case("i") => {
            s.marker_in = Some(s.snapshot.transport.position_ms);
            s.notice = "In point set. Press O to mark the range.".into();
        }
        Key::Text(value) if value.eq_ignore_ascii_case("o") => s.mark(),
        Key::Text(value) if value == "+" || value == "=" => timeline::zoom(s, 0.5),
        Key::Text(value) if value == "-" => timeline::zoom(s, 2.0),
        Key::Escape => {
            s.dialog = None;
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
    let right = if width > 1300.0 { 236.0 } else { 208.0 };
    // Give source text about half the wide layout while preserving a usable monitor.
    let left = (width * 0.47).min(width - right - 480.0).max(360.0);
    let main_h = (height - 52.0 - 310.0 - 26.0).max(250.0);
    let mut root = col()
        .key("workspace")
        .w_full()
        .h_full()
        .fill(c(BG))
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
        .child(timeline::view(s, width))
        .child(
            row()
                .w_full()
                .h(26.0)
                .px(14.0)
                .center_y()
                .justify_between()
                .fill(c(PANEL))
                .border_sides([1.0, 0.0, 0.0, 0.0], c(LINE))
                .child(
                    label(
                        s.error
                            .as_ref()
                            .or(s.snapshot.recovery.error.as_ref())
                            .unwrap_or(&s.notice),
                        10.0,
                        if s.error.is_some() || s.snapshot.recovery.error.is_some() {
                            "#f09b95"
                        } else {
                            MUTED
                        },
                    )
                    .truncate()
                    .grow(1.0),
                )
                .child(mono(
                    "SPACE play   I / O range   M mark   +/- zoom",
                    9.0,
                    MUTED,
                )),
        );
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
    // Cancel and join a running setup check so its helper group stops with the app.
    s.setup_check = None;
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
    #[test]
    fn inference_download_consent_defaults_off_and_resets_on_action_or_model_change() {
        let mut rt = runtime(1120.0, 760.0);
        click(&mut rt, "import");
        click(&mut rt, "action-Transcribe");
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
        click(&mut rt, "waveform");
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
        assert_eq!(rt.state.engine.snapshot().project.markers.len(), before + 1);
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
        assert!((0.45..=0.50).contains(&(panel_width / 1480.0)));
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
            element_text(&rt, "chat-author-aligned-chat"),
            "Display Name"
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
        project.chat = vec![chat("ten", 10_400, "Chat at ten seconds")];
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
            .execute_json(json!({"command":"seek","position_ms":10_500}))
            .unwrap();
        settle(&mut rt);
        assert!(rt.scroll_offset_f64("source-table").unwrap().1 > initial_offset);
        assert!(rt.find("word-long-10").is_some());
        assert!(rt.find("chat-ten").is_some());
        let transcript = rect(&rt, "source-transcript-10000");
        let chat_rect = rect(&rt, "source-chat-10000");
        assert!((transcript[1] - chat_rect[1]).abs() < 0.5);
        click(&mut rt, "word-long-10");
        assert_eq!(rt.state.snapshot.transport.position_ms, 10_000);
        click(&mut rt, "chat-ten");
        assert_eq!(rt.state.snapshot.transport.position_ms, 10_400);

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
        assert_eq!(element_text(&rt, "chat-text-long-chat"), long_chat);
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

        rt.state
            .dispatch(json!({"command":"import_project","project":project,"discard_unsaved":true}));
        assert!(!rt.state.snapshot.transport.external_clock);
        rt.frame(0.016);
        assert!(rt.state.player.is_some());
        assert!(rt.state.snapshot.transport.external_clock);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn reverse_in_out_marks_the_selected_range() {
        let mut rt = runtime(1480.0, 940.0);
        rt.state.marker_in = Some(60_000);
        rt.state.seek(30_000);
        rt.state.mark();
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

        let mut rt = runtime_with(recovering_demo(&dir), 1480.0, 940.0);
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
    #[cfg(unix)]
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
        click(&mut rt, "waveform");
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
}
