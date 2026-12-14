use super::*;
use cliptit_core::{PreparationStatus, PrepareStage, StageStatus};
use rune::{Anim, ScrollSpec, text_input};

const MODAL_MARGIN: f32 = 48.0;
const ERROR_COLOR: &str = "#f09b95";

fn modal_bounds(width: f32, height: f32, preferred_w: f32) -> (f32, f32) {
    let modal_w = (width - MODAL_MARGIN)
        .clamp(320.0, preferred_w)
        .min(width.max(1.0));
    let modal_max_h = (height - MODAL_MARGIN).max(200.0).min(height.max(1.0));
    (modal_w, modal_max_h)
}

fn error_band(key: &str, error: &str) -> El {
    col()
        .key(format!("{key}-box"))
        .w_full()
        .min_w(0.0)
        .max_h(110.0)
        .frame_motion(Anim::INSTANT)
        .border_sides([1.0, 0.0, 0.0, 0.0], c(LINE))
        .scroll(ScrollSpec::default())
        .child(
            col()
                .w_full()
                .min_w(0.0)
                .px(24.0)
                .py(10.0)
                .child(wrapped_label(error, 11.0, ERROR_COLOR).key(key)),
        )
}

fn dismiss(s: &mut State) {
    if s.dialog == Some(Dialog::Subtitle) {
        editor::captions::close(s);
    } else {
        markers::close(s);
        s.dialog = None;
    }
}

pub(super) fn view(s: &State, kind: Dialog, width: f32, height: f32) -> El {
    let preferred_w = if kind == Dialog::Marker { 460.0 } else { 650.0 };
    let (modal_w, modal_max_h) = modal_bounds(width, height, preferred_w);
    let (body_content, footer) = match kind {
        Dialog::Export(version) => export(s, version),
        Dialog::Import => import(s),
        Dialog::Settings => settings(s),
        Dialog::Setup => setup(s),
        Dialog::Subtitle => editor::captions::dialog(s),
        Dialog::Marker => markers::editor(s),
    };
    let header = row()
        .key("dialog-header")
        .w_full()
        .px(24.0)
        .pt(24.0)
        .pb(14.0)
        .gap(12.0)
        .justify_between()
        .items_start()
        .child(
            row_label(
                match kind {
                    Dialog::Export(_) => "Export timeline",
                    Dialog::Import => "Import and analyze",
                    Dialog::Settings => "Workspace settings",
                    Dialog::Setup => "Local setup check",
                    Dialog::Subtitle => editor::captions::title(s),
                    Dialog::Marker => match s.marker_draft.as_ref().and_then(|d| d.id.as_ref()) {
                        Some(_) => "Edit marker",
                        None => "New marker",
                    },
                },
                22.0,
                INK,
            )
            .font(TextStyle::new(22.0, 550.0)),
        )
        .child(button("close-dialog", "Close", false, dismiss));
    let body = col()
        .key("dialog-body")
        .w_full()
        .min_w(0.0)
        .shrink()
        .min_h(0.0)
        .frame_motion(Anim::INSTANT)
        .scroll(ScrollSpec::default())
        .child(
            col()
                .w_full()
                .min_w(0.0)
                .px(24.0)
                .pb(18.0)
                .child(body_content),
        );
    let mut dialog = col()
        .key("dialog")
        .role("dialog")
        .modal(false, dismiss)
        .label(match kind {
            Dialog::Export(_) => "Export timeline",
            Dialog::Import => "Import and analyze source",
            Dialog::Settings => "Settings",
            Dialog::Setup => "Local setup check",
            Dialog::Subtitle => editor::captions::title(s),
            Dialog::Marker => "Marker editor",
        })
        .w(modal_w)
        .max_h(modal_max_h)
        .shrink()
        .min_h(0.0)
        .frame_motion(Anim::INSTANT)
        .radius(8.0)
        .fill(c(PANEL))
        .border(1.0, c(LINE))
        .clip_soft(0.0)
        .child(header)
        .child(body);
    // The marker input submits its own text. Leave focused controls in
    // charge of Enter so Cancel and Delete cannot save the draft.
    if let Some(error) = &s.error {
        dialog = dialog.child(error_band("dialog-error", error));
    }
    dialog = dialog.child(
        row()
            .key("dialog-footer")
            .w_full()
            .px(24.0)
            .py(16.0)
            .gap(12.0)
            .center_y()
            .justify_between()
            .border_sides([1.0, 0.0, 0.0, 0.0], c(LINE))
            .child(footer),
    );
    col()
        .key("dialog-overlay")
        .absolute(0.0, 0.0)
        .size(width, height)
        .padding(MODAL_MARGIN * 0.5)
        .fill(c("#000000").alpha(0.65))
        .center()
        .child(dialog)
}

fn export(s: &State, version: u64) -> (El, El) {
    let path = text_input(&s.export_path, TextStyle::new(13., 450.))
        .key("export-path")
        .label("Output MP4 path")
        .single_line()
        .placeholder("/path/to/clip.mp4", c(MUTED))
        .w_full()
        .h(40.)
        .px(12.)
        .fill(c(BG))
        .on_edit(|s: &mut State| &mut s.export_path);
    let body = col().w_full().gap(12.)
        .child(wrapped_label(
            "Enter a new MP4 file path. Export uses the full timeline at 30 fps. Captions are a selectable text track.",
            13., MUTED,
        ))
        .child(path);
    let button = action_button(
        "run-export",
        "Export MP4",
        true,
        !s.export_path.text.trim().is_empty(),
        move |s| {
            if s.try_dispatch(json!({"command":"export_timeline","expected_version":version,"path":s.export_path.text.trim()})) {
                s.dialog = None;
            }
        },
    );
    (body, button)
}
fn import(s: &State) -> (El, El) {
    let mut actions = row().w_full().flex_wrap().gap(6.0);
    for action in [
        "Prepare stream",
        "Local media",
        "YouTube / Twitch VOD",
        "Replay chat",
        "Waveform",
        "Transcribe",
        "Audio classes",
        "Open project",
        "Save project",
        "Import artifact",
    ] {
        actions = actions.child(button(
            format!("action-{action}"),
            action,
            s.import_action == action,
            move |s| {
                if s.import_action != action {
                    s.input = TextEdit::new(if action == "Save project" {
                        s.snapshot.project_path.as_deref().unwrap_or("")
                    } else {
                        ""
                    });
                    if matches!(action, "Transcribe" | "Audio classes") {
                        s.model_path = TextEdit::new("");
                        s.allow_model_download = false;
                    }
                    s.prepare_consent = false;
                }
                s.import_action = action;
                s.error = None;
            },
        ));
    }
    let placeholder = match s.import_action {
        "Prepare stream" => "https://www.twitch.tv/videos/... or YouTube VOD URL",
        "YouTube / Twitch VOD" | "Replay chat" => {
            "https://www.youtube.com/watch?v=... or Twitch VOD URL"
        }
        "Open project" | "Save project" => "/path/to/project.cliptit.json",
        "Import artifact" => "/path/to/analysis.json",
        _ => "/path/to/recording.mp4 (empty uses active source)",
    };
    let input = text_input(&s.input, TextStyle::new(13.0, 450.0))
        .key("import-input")
        .label("Source URL or file path")
        .single_line()
        .placeholder(placeholder, c(MUTED))
        .w_full()
        .h(40.0)
        .px(12.0)
        .fill(c(BG))
        .radius(4.0)
        .border(1.0, c(LINE))
        .on_edit(|s: &mut State| &mut s.input);
    let mut content = col()
        .key("import-content")
        .w_full()
        .min_w(0.0)
        .gap(16.0)
        .child(wrapped_label(
            "Bring the source and its evidence onto one timeline.",
            12.0,
            MUTED,
        ))
        .child(actions)
        .child(wrapped_label("SOURCE URL OR FILE PATH", 10.0, MUTED))
        .child(input);
    if s.import_action == "Prepare stream" {
        content = prepare_panel(s, content);
    } else if s.import_action == "Transcribe" {
        let mut models = row().w_full().flex_wrap().gap(6.0);
        for (name, model) in [
            ("Cohere 2 Nano", "cohere-transcribe-2.0-nano"),
            ("Cohere 2", "cohere-transcribe-2.0"),
            ("Parakeet v3", "parakeet-tdt-0.6b-v3"),
        ] {
            models = models.child(button(
                format!("model-{model}"),
                name,
                s.asr_model == model,
                move |s| {
                    s.asr_model = model;
                    s.allow_model_download = false;
                },
            ));
        }
        content = content
            .child(wrapped_label("TRANSCRIPTION MODEL", 10.0, MUTED))
            .child(models)
            .child(wrapped_label(
                "Model file / cache path (optional for Python adapters)",
                11.0,
                MUTED,
            ))
            .child(
                text_input(&s.model_path, TextStyle::new(12.0, 450.0))
                    .key("model-path")
                    .label("Local model path")
                    .single_line()
                    .placeholder("Local model directory or GGUF file", c(MUTED))
                    .w_full()
                    .h(36.0)
                    .px(10.0)
                    .fill(c(BG))
                    .radius(4.0)
                    .border(1.0, c(LINE))
                    .on_edit(|s: &mut State| &mut s.model_path),
            )
            .child(
                wrapped_label(
                    "Local GGUF files run through the native helper. Python model adapters need their inference packages. Download is off unless you enable it below.",
                    11.0,
                    MUTED,
                )
                .key("import-help-text"),
            );
    } else if s.import_action == "Audio classes" {
        content = content
            .child(wrapped_label(
                "Local YAMNet SavedModel directory (optional)",
                11.0,
                MUTED,
            ))
            .child(
                text_input(&s.model_path, TextStyle::new(12.0, 450.0))
                    .key("model-path")
                    .label("Local YAMNet SavedModel path")
                    .single_line()
                    .placeholder("Local SavedModel path, or enable download below", c(MUTED))
                    .w_full()
                    .h(36.0)
                    .px(10.0)
                    .fill(c(BG))
                    .radius(4.0)
                    .border(1.0, c(LINE))
                    .on_edit(|s: &mut State| &mut s.model_path),
            )
            .child(
                wrapped_label(
                    "Runs Google YAMNet locally. TensorFlow and tensorflow-hub must be installed. Class colors show model evidence.",
                    12.0,
                    MUTED,
                )
                .key("import-help-text"),
            );
    } else if s.import_action == "Local media" {
        content = content.child(
            wrapped_label(
                "Local video imports create an H.264/AAC playback proxy when needed. The original recording stays unchanged. Conversion runs as a cancellable background job.",
                12.0,
                MUTED,
            )
            .key("import-help-text"),
        );
    } else if matches!(s.import_action, "YouTube / Twitch VOD" | "Replay chat") {
        content = content.child(
            wrapped_label(
                "Downloads use optional yt-dlp or chat-downloader tools. Replay availability depends on the source. Downloads run as cancellable background jobs.",
                12.0,
                MUTED,
            )
            .key("import-help-text"),
        );
    }
    if matches!(s.import_action, "Transcribe" | "Audio classes") {
        content = content.child(
            row()
                .w_full()
                .gap(12.0)
                .justify_between()
                .center_y()
                .child(row_label(
                    "Allow this action to download missing model weights",
                    11.0,
                    MUTED,
                ))
                .child(button(
                    "allow-model-download",
                    if s.allow_model_download {
                        "Allowed"
                    } else {
                        "Off"
                    },
                    s.allow_model_download,
                    |s| s.allow_model_download = !s.allow_model_download,
                )),
        );
    }
    let footer = row()
        .w_full()
        .gap(12.0)
        .justify_between()
        .center_y()
        .child(row_label(
            "Jobs report results in the inspector.",
            11.0,
            MUTED,
        ))
        .child(action_button(
            "run-import",
            match s.import_action {
                "Save project" => "Save project",
                "Prepare stream" => "Prepare",
                _ => "Run action",
            },
            true,
            !(s.import_action == "Prepare stream" && preparation_running(s)),
            run_action,
        ));
    (content, footer)
}

fn latest_preparation(s: &State) -> Option<&cliptit_core::Preparation> {
    s.snapshot.preparations.last()
}

fn preparation_running(s: &State) -> bool {
    latest_preparation(s)
        .is_some_and(|preparation| preparation.status == PreparationStatus::Running)
}

fn megabytes(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{:.1} GB", bytes as f64 / 1e9)
    } else {
        format!("{} MB", bytes.div_ceil(1_000_000))
    }
}

/// Measured job progress for a stage, when its helper reports it.
fn stage_progress(s: &State, stage: &cliptit_core::PreparationStageState) -> Option<String> {
    let job = s
        .snapshot
        .jobs
        .iter()
        .find(|job| Some(&job.id) == stage.job_id.as_ref())?;
    let progress = job.progress.as_ref()?;
    match (progress.processed_ms, progress.duration_ms) {
        (Some(done), Some(total)) if total > 0 => Some(format!(
            "{:?} {}%",
            progress.phase,
            (done.min(total) * 100 / total)
        )),
        _ => progress
            .messages
            .map(|messages| format!("{messages} messages"))
            .or_else(|| Some(format!("{:?}", progress.phase))),
    }
}

fn stage_color(status: StageStatus) -> &'static str {
    match status {
        StageStatus::Succeeded | StageStatus::Reused => CYAN,
        StageStatus::Warning | StageStatus::Skipped => AMBER,
        StageStatus::Failed | StageStatus::Cancelled => ERROR_COLOR,
        _ => MUTED,
    }
}

fn status_word(status: StageStatus) -> &'static str {
    match status {
        StageStatus::Pending => "waiting",
        StageStatus::Running => "running",
        StageStatus::Succeeded => "ready",
        StageStatus::Reused => "reused",
        StageStatus::Warning => "warning",
        StageStatus::Skipped => "skipped",
        StageStatus::NotApplicable => "n/a",
        StageStatus::Failed => "failed",
        StageStatus::Cancelled => "cancelled",
    }
}

/// One-link preparation: model choice, setup consent, and stage status.
fn prepare_panel(s: &State, mut content: El) -> El {
    let mut models = row().w_full().flex_wrap().gap(6.0);
    for (name, model) in [
        ("Auto (local)", "auto"),
        ("Cohere 2 Nano", "cohere-transcribe-2.0-nano"),
        ("Cohere 2", "cohere-transcribe-2.0"),
        ("Parakeet v3", "parakeet-tdt-0.6b-v3"),
    ] {
        models = models.child(button(
            format!("prepare-model-{model}"),
            name,
            s.prepare_asr == model,
            move |s| {
                s.prepare_asr = model;
                s.prepare_consent = false;
                // A setup list for another model must not take consent.
                // Check setup again for this choice before any agreement.
                if let Some(preparation) = latest_preparation(s)
                    && preparation.status == PreparationStatus::NeedsSetup
                    && planned_model(preparation) != model
                {
                    let id = preparation.id.clone();
                    s.dispatch(json!({"command":"retry_preparation","id":id,
                        "asr_model":model,"plan_only":true}));
                }
            },
        ));
    }
    content = content
        .child(wrapped_label("TRANSCRIPTION MODEL", 10.0, MUTED))
        .child(models)
        .child(
            wrapped_label(
                "One link prepares playable media, replay chat, a waveform, a word-timed transcript, YAMNet class bands, and chat activity and unique-author graphs. Transcripts run locally through the native GGUF helper. Results that already exist for this link, media, and model are reused. Nothing downloads without your consent below.",
                12.0,
                MUTED,
            )
            .key("import-help-text"),
        );
    let Some(preparation) = latest_preparation(s) else {
        return content;
    };
    let source = preparation
        .options
        .url
        .clone()
        .or_else(|| preparation.options.input_path.clone())
        .unwrap_or_default();
    let mut stages = col().key("prepare-stages").w_full().min_w(0.0).gap(4.0);
    for stage in &preparation.stages {
        let mut detail = stage.message.clone();
        if stage.status == StageStatus::Running
            && let Some(progress) = stage_progress(s, stage)
        {
            detail = progress;
        }
        if stage.stage == PrepareStage::Setup
            && let Some(download) = &preparation.download
        {
            detail = format!(
                "{} {} of {}",
                download.model_id,
                megabytes(download.bytes),
                megabytes(download.total_bytes)
            );
        }
        stages = stages.child(
            row()
                .key(format!("prepare-stage-{:?}", stage.stage))
                .w_full()
                .min_w(0.0)
                .gap(10.0)
                .center_y()
                .child(
                    row_label(stage.stage.label(), 11.0, INK)
                        .w(210.0)
                        .truncate(),
                )
                .child(mono(status_word(stage.status), 10.0, stage_color(stage.status)).w(70.0))
                .child(
                    label(detail.clone(), 10.0, MUTED)
                        .help_when_truncated(detail)
                        .truncate()
                        .grow(1.0)
                        .min_w(0.0),
                ),
        );
    }
    content = content
        .child(divider())
        .child(wrapped_label(
            format!("PREPARATION / {:?} / {source}", preparation.status).to_uppercase(),
            10.0,
            MUTED,
        ))
        .child(wrapped_label(preparation.message.clone(), 12.0, INK).key("prepare-message"))
        .child(stages);
    if preparation.status == PreparationStatus::NeedsSetup
        && let Some(setup) = &preparation.setup
    {
        content = content.child(setup_needs(s, preparation, setup));
    }
    let id = preparation.id.clone();
    let mut actions = row().w_full().gap(8.0).justify_end();
    match preparation.status {
        PreparationStatus::Running => {
            actions = actions.child(button(
                "prepare-cancel",
                "Cancel preparation",
                false,
                move |s| {
                    s.dispatch(json!({"command":"cancel_preparation","id":id}));
                },
            ));
        }
        PreparationStatus::Partial | PreparationStatus::Failed | PreparationStatus::Cancelled => {
            actions = actions.child(button(
                "prepare-retry",
                "Retry unfinished stages",
                false,
                move |s| {
                    s.dispatch(json!({"command":"retry_preparation","id":id,
                        "asr_model":s.prepare_asr}));
                },
            ));
        }
        _ => {}
    }
    content.child(actions)
}

/// The ASR choice the preparation's setup list was planned for.
fn planned_model(preparation: &cliptit_core::Preparation) -> &str {
    preparation.options.asr_model.as_deref().unwrap_or("auto")
}

/// Missing items with sizes and licenses, and the explicit consent control.
fn setup_needs(s: &State, preparation: &cliptit_core::Preparation, setup: &Value) -> El {
    let id = preparation.id.as_str();
    // The list is for the visible model only. Otherwise it must be planned again.
    let current = planned_model(preparation) == s.prepare_asr;
    let mut list = col()
        .key("prepare-setup")
        .w_full()
        .min_w(0.0)
        .gap(6.0)
        .child(wrapped_label("ONE-TIME SETUP", 10.0, AMBER))
        .child(
            wrapped_label(
                if current {
                    format!(
                        "Planned for transcription model: {}",
                        planned_model(preparation)
                    )
                } else {
                    format!(
                        "This list is for {}. Select a model again to check setup for {}.",
                        planned_model(preparation),
                        s.prepare_asr
                    )
                },
                11.0,
                if current { MUTED } else { ERROR_COLOR },
            )
            .key("prepare-plan-model"),
        );
    let groups: Vec<&str> = setup["dependency_groups"]
        .as_array()
        .map(|groups| groups.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    for group in &groups {
        list = list.child(wrapped_label(
            format!("Install dependency group \"{group}\" (packages only, no weights)"),
            11.0,
            INK,
        ));
    }
    let downloads = setup["model_downloads"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    for model in &downloads {
        let bytes = model["bytes"].as_u64().unwrap_or(0);
        let size = if model["bytes_exact"] == true {
            megabytes(bytes)
        } else {
            format!("about {}", megabytes(bytes))
        };
        list = list.child(wrapped_label(
            format!(
                "Download {} - {size} - license {} ({}) - from {}",
                model["name"].as_str().unwrap_or_default(),
                model["license"].as_str().unwrap_or_default(),
                model["license_url"].as_str().unwrap_or_default(),
                model["url"]
                    .as_str()
                    .unwrap_or_default()
                    .split('/')
                    .take(3)
                    .collect::<Vec<_>>()
                    .join("/"),
            ),
            11.0,
            INK,
        ));
    }
    for blocker in setup["blockers"].as_array().into_iter().flatten() {
        list = list.child(wrapped_label(
            blocker.as_str().unwrap_or_default(),
            11.0,
            ERROR_COLOR,
        ));
    }
    let total = setup["download_bytes"].as_u64().unwrap_or(0);
    let installable = !groups.is_empty() || !downloads.is_empty();
    let blocked = setup["blockers"]
        .as_array()
        .is_some_and(|blockers| !blockers.is_empty());
    if installable {
        list = list.child(
            row()
                .w_full()
                .gap(12.0)
                .justify_between()
                .center_y()
                .child(row_label(
                    format!(
                        "I agree to install these items{} and accept the licenses",
                        if total > 0 {
                            format!(" (download {})", megabytes(total))
                        } else {
                            String::new()
                        }
                    ),
                    11.0,
                    MUTED,
                ))
                .child(button(
                    "prepare-consent",
                    if s.prepare_consent { "Agreed" } else { "Off" },
                    s.prepare_consent,
                    move |s| s.prepare_consent = current && !s.prepare_consent,
                )),
        );
    }
    let consent_id = id.to_string();
    let partial_id = id.to_string();
    list.child(
        row()
            .w_full()
            .gap(8.0)
            .justify_end()
            .child(button(
                "prepare-partial",
                "Continue without missing items",
                false,
                move |s| {
                    s.prepare_consent = false;
                    s.dispatch(json!({"command":"retry_preparation","id":partial_id,
                        "asr_model":s.prepare_asr,"allow_partial":true}));
                },
            ))
            .child(action_button(
                "prepare-download",
                if installable {
                    "Install and continue"
                } else {
                    "Continue"
                },
                true,
                current
                    && if installable {
                        s.prepare_consent
                    } else {
                        !blocked
                    },
                move |s| {
                    // Consent covers the listed plan; the core downloads only
                    // the models this list named, for this model choice.
                    let consent = installable && s.prepare_consent;
                    s.prepare_consent = false;
                    s.dispatch(json!({"command":"retry_preparation","id":consent_id,
                        "asr_model":s.prepare_asr,
                        "allow_model_download":consent,"install_dependencies":consent}));
                },
            )),
    )
}

fn run_action(s: &mut State) {
    let input = s.input.text.trim().to_string();
    if s.import_action == "Prepare stream" {
        s.prepare_consent = false;
        let command = json!({"command":"prepare_source","url":input,"asr_model":s.prepare_asr});
        if s.try_dispatch(command) {
            s.notice = "Preparing the source. Stage status is in Import and analyze.".into();
        } else if s.confirm.is_some() {
            s.dialog = None;
        }
        return;
    }
    let command = match s.import_action {
        "Open project" => json!({"command":"load_project","path":input}),
        "Save project" => {
            json!({"command":"save_project","path":if input.is_empty() {None} else {Some(input)}})
        }
        "Import artifact" => json!({"command":"import_artifact","path":input}),
        action => {
            let operation = match action {
                "Local media" => "probe_media",
                "YouTube / Twitch VOD" => "download_vod",
                "Replay chat" => "download_chat",
                "Waveform" => "waveform",
                "Transcribe" => "transcribe",
                _ => "classify",
            };
            let url =
                matches!(operation, "download_vod" | "download_chat").then_some(input.clone());
            let path = (!matches!(operation, "download_vod" | "download_chat")
                && !input.is_empty())
            .then_some(input);
            json!({"command":"start_job","request":{"operation":operation,"url":url,"input_path":path,
                "model":if operation=="transcribe" {Some(s.asr_model)} else {None},
                "model_path":if !matches!(operation,"transcribe"|"classify") || s.model_path.text.trim().is_empty() {None} else {Some(s.model_path.text.trim())},
                "allow_model_download":matches!(operation,"transcribe"|"classify") && s.allow_model_download}})
        }
    };
    if s.try_dispatch(command) {
        s.dialog = None;
        s.notice = if s.import_action == "Save project" {
            "Project saved.".into()
        } else {
            "Action accepted. Unsaved analysis is kept for crash recovery until you save.".into()
        };
    } else if s.confirm.is_some() {
        // The core asked for a decision about unsaved work.
        s.dialog = None;
    }
}

fn work_summary(unsaved: bool, active_jobs: u64) -> String {
    match (unsaved, active_jobs) {
        (true, 0) => "This project has unsaved changes.".into(),
        (false, jobs) => format!("{jobs} analysis job(s) are still running and will be cancelled."),
        (true, jobs) => format!(
            "This project has unsaved changes, and {jobs} analysis job(s) are still running and will be cancelled."
        ),
    }
}

fn confirm_frame(title: &str, body: El, actions: El, s: &State, width: f32, height: f32) -> El {
    let (modal_w, modal_max_h) = modal_bounds(width, height, 560.0);
    let mut dialog = col()
        .key("confirm-dialog")
        .role("alertdialog")
        .modal(false, |s: &mut State| s.confirm = None)
        .label(title)
        .w(modal_w)
        .max_h(modal_max_h)
        .shrink()
        .min_h(0.0)
        .frame_motion(Anim::INSTANT)
        .radius(8.0)
        .fill(c(PANEL))
        .border(1.0, c(AMBER))
        .clip_soft(0.0)
        .child(
            col().w_full().min_w(0.0).px(24.0).pt(24.0).pb(14.0).child(
                wrapped_label(title, 20.0, INK)
                    .font(TextStyle::new(20.0, 550.0))
                    .key("confirm-title"),
            ),
        )
        .child(
            col()
                .key("confirm-body")
                .w_full()
                .min_w(0.0)
                .shrink()
                .min_h(0.0)
                .frame_motion(Anim::INSTANT)
                .scroll(ScrollSpec::default())
                .child(col().w_full().min_w(0.0).px(24.0).pb(16.0).child(body)),
        );
    if let Some(error) = &s.error {
        dialog = dialog.child(error_band("confirm-error", error));
    }
    dialog = dialog.child(
        row()
            .key("confirm-footer")
            .w_full()
            .px(24.0)
            .py(16.0)
            .border_sides([1.0, 0.0, 0.0, 0.0], c(LINE))
            .child(actions),
    );
    col()
        .key("confirm-overlay")
        .absolute(0.0, 0.0)
        .size(width, height)
        .padding(MODAL_MARGIN * 0.5)
        .fill(c("#000000").alpha(0.7))
        .center()
        .child(dialog)
}

fn continue_replacement(s: &mut State, discard: bool) {
    let Some(Confirm::Replace { command, .. }) = s.confirm.take() else {
        return;
    };
    let prepare = command["command"] == "prepare_source";
    let command = if discard {
        with_discard(command)
    } else {
        command
    };
    if s.try_dispatch(command) && prepare {
        s.import_action = "Prepare stream";
        s.dialog = Some(Dialog::Import);
    }
}

pub(super) fn confirm(s: &State, confirm: &Confirm, width: f32, height: f32) -> El {
    let path = s.snapshot.project_path.clone();
    let save_hint = match &path {
        Some(path) => format!("Save writes {path}."),
        None => "This project has no file yet. Save as opens the save dialog.".into(),
    };
    let save_title = if path.is_some() { "Save" } else { "Save as..." };
    match confirm {
        Confirm::DeleteClip { id, revision } => {
            let id = id.clone();
            let revision = *revision;
            let actions=row().w_full().justify_end().gap(8.0)
                .child(button("confirm-cancel","Cancel",false,|s|s.confirm=None))
                .child(button("confirm-delete-clip","Delete clip and edits",false,move |s|{
                    if s.try_dispatch(json!({"command":"delete_edited_clip","id":id,"expected_project_revision":revision})) {
                        s.confirm=None;
                        s.notice="Clip deleted".into();
                    }
                }));
            confirm_frame(
                "Delete this edited clip?",
                wrapped_label(
                    "This removes the clip and its entire sequence. The source recording and other clips will stay intact.",
                    13.0,
                    INK,
                ),
                actions,
                s,
                width,
                height,
            )
        }
        Confirm::Replace {
            unsaved,
            active_jobs,
            ..
        } => {
            let (unsaved, active_jobs) = (*unsaved, *active_jobs);
            let body = col()
                .w_full()
                .min_w(0.0)
                .gap(8.0)
                .child(wrapped_label(work_summary(unsaved, active_jobs), 13.0, INK))
                .child(wrapped_label(
                    "Continuing replaces the open project. Discarded work is not kept for recovery.",
                    12.0,
                    MUTED,
                ))
                .child(wrapped_label(save_hint, 11.0, MUTED).key("confirm-save-hint"));
            let mut actions = row().w_full().flex_wrap().gap(8.0).justify_end();
            if unsaved {
                actions = actions.child(button("confirm-save", save_title, true, |s| {
                    if s.snapshot.project_path.is_none() {
                        s.open_save_dialog();
                        s.notice = "Save the project, then repeat the action.".into();
                    } else if s.save_current() {
                        continue_replacement(s, false);
                    }
                }));
            }
            let actions = actions
                .child(button(
                    "confirm-discard",
                    "Discard and continue",
                    false,
                    |s| continue_replacement(s, true),
                ))
                .child(button("confirm-cancel", "Cancel", false, |s| {
                    s.confirm = None
                }));
            confirm_frame("Replace the open project?", body, actions, s, width, height)
        }
        Confirm::Quit {
            unsaved,
            active_jobs,
        } => {
            let (unsaved, active_jobs) = (*unsaved, *active_jobs);
            let body = col()
                .w_full()
                .min_w(0.0)
                .gap(8.0)
                .child(wrapped_label(work_summary(unsaved, active_jobs), 13.0, INK))
                .child(wrapped_label(save_hint, 11.0, MUTED).key("confirm-save-hint"));
            let mut actions = row().w_full().flex_wrap().gap(8.0).justify_end();
            if unsaved {
                actions = actions.child(button_tx(
                    "confirm-save",
                    if path.is_some() {
                        "Save and quit"
                    } else {
                        "Save as..."
                    },
                    true,
                    |s, tx| {
                        if s.snapshot.project_path.is_none() {
                            s.open_save_dialog();
                            s.notice = "Save the project, then quit again.".into();
                        } else if s.save_current() {
                            s.confirm = None;
                            tx.quit();
                        }
                    },
                ));
            }
            let actions = actions
                .child(button_tx(
                    "confirm-discard",
                    if unsaved {
                        "Quit without saving"
                    } else {
                        "Cancel jobs and quit"
                    },
                    false,
                    |s, tx| {
                        s.confirm = None;
                        s.discard_on_quit = true;
                        tx.quit();
                    },
                ))
                .child(button("confirm-cancel", "Cancel", false, |s| {
                    s.confirm = None
                }));
            confirm_frame("Quit CliptIt Studio?", body, actions, s, width, height)
        }
        Confirm::Recover(entries) => {
            let mut list = col().w_full().min_w(0.0).gap(8.0);
            for (index, entry) in entries.iter().enumerate() {
                let session = entry.session_id.clone();
                let discard = entry.session_id.clone();
                let detail = match &entry.error {
                    Some(error) => format!("Unreadable snapshot: {error}"),
                    None => format!(
                        "{} analysis result(s). {}",
                        entry.artifacts.len(),
                        entry
                            .project_path
                            .as_deref()
                            .map(|path| format!("From {path}"))
                            .unwrap_or_else(|| "Never saved".into())
                    ),
                };
                let mut item = row()
                    .key(format!("recovery-entry-{index}"))
                    .w_full()
                    .min_w(0.0)
                    .gap(8.0)
                    .items_start()
                    .child(
                        col()
                            .grow(1.0)
                            .min_w(0.0)
                            .gap(2.0)
                            .child(
                                wrapped_label(
                                    if entry.title.is_empty() {
                                        "Unknown project"
                                    } else {
                                        &entry.title
                                    },
                                    13.0,
                                    INK,
                                )
                                .key(format!("recovery-title-{index}")),
                            )
                            .child(
                                wrapped_label(detail, 11.0, MUTED)
                                    .key(format!("recovery-detail-{index}")),
                            ),
                    );
                if entry.error.is_none() {
                    item = item.child(button(
                        format!("recover-{index}"),
                        "Recover",
                        true,
                        move |s| {
                            let command = json!({"command":"recover_project","session_id":session});
                            if s.try_dispatch(command) {
                                s.confirm = None;
                                s.notice = "Recovered project. Save it to keep the result.".into();
                            }
                        },
                    ));
                }
                list = list.child(item.child(button(
                    format!("discard-recovery-{index}"),
                    "Discard",
                    false,
                    move |s| {
                        let command = json!({"command":"discard_recovery","session_id":discard});
                        if s.try_dispatch(command)
                            && let Some(Confirm::Recover(entries)) = &mut s.confirm
                        {
                            entries.retain(|entry| entry.session_id != discard);
                            if entries.is_empty() {
                                s.confirm = None;
                            }
                        }
                    },
                )));
            }
            let body = col()
                .w_full()
                .min_w(0.0)
                .gap(10.0)
                .child(wrapped_label(
                    "CliptIt Studio stopped before this work was saved. Recovered projects open unsaved. Saved project files were not changed.",
                    12.0,
                    MUTED,
                ))
                .child(list);
            let actions = row().w_full().flex_wrap().justify_end().child(button(
                "recover-later",
                "Later",
                false,
                |s| s.confirm = None,
            ));
            confirm_frame("Recover unsaved work?", body, actions, s, width, height)
        }
    }
}

fn settings(s: &State) -> (El, El) {
    let enabled = s.snapshot.settings.scripting_api_enabled;
    let endpoint = s
        .server
        .as_ref()
        .map(|server| server.discovery().url.clone())
        .unwrap_or_else(|| "Stopped".into());
    let mut content = col()
        .key("settings-content")
        .w_full()
        .min_w(0.0)
        .gap(16.0)
        .child(
            wrapped_label("SCRIPTING API", 10.0, CYAN)
                .font(TextStyle::new(10.0, 600.0).tracking(1.2)),
        )
        .child(
            wrapped_label(
                "The API gives scripts and agents the same commands as the editor. It binds to 127.0.0.1 and requires a fresh bearer token at each start.",
                13.0,
                INK,
            )
            .key("settings-api-description"),
        )
        .child(
            row()
                .w_full()
                .gap(12.0)
                .justify_between()
                .center_y()
                .child(row_label("Start the API at every launch", 13.0, INK))
                .child(button(
                    "permanent-api",
                    if enabled { "Enabled" } else { "Disabled" },
                    enabled,
                    |s| {
                        let mut settings = s.snapshot.settings.clone();
                        settings.scripting_api_enabled = !settings.scripting_api_enabled;
                        s.dispatch(json!({"command":"update_settings","settings":settings}));
                    },
                )),
        )
        .child(wrapped_mono(
            format!("Current endpoint: {endpoint}"),
            11.0,
            MUTED,
        ))
        .child(wrapped_label(
            "The top bar API button changes only this session. CLI: --headless --scripting-api. The port and token are printed to stdout.",
            12.0,
            MUTED,
        ))
        .child(divider())
        .child(
            wrapped_label("TIMELINE SYNC", 10.0, CYAN)
                .font(TextStyle::new(10.0, 600.0).tracking(1.2)),
        )
        .child(
            row()
                .w_full()
                .gap(12.0)
                .justify_between()
                .center_y()
                .child(row_label("Follow the playhead in text lists", 13.0, INK))
                .child(button(
                    "settings-follow",
                    if s.snapshot.settings.follow_playhead {
                        "On"
                    } else {
                        "Off"
                    },
                    s.snapshot.settings.follow_playhead,
                    State::toggle_follow,
                )),
        )
        .child(
            row()
                .w_full()
                .gap(10.0)
                .center_y()
                .child(row_label("Chat offset", 13.0, INK))
                .child(button("chat-earlier", "-0.5s", false, |s| {
                    s.dispatch(json!({"command":"set_chat_delay","delay_ms":s.snapshot.settings.chat_delay_ms.saturating_sub(500)}))
                }))
                .child(
                    mono(
                        format!("{:+.1}s", s.snapshot.settings.chat_delay_ms as f64 / 1000.0),
                        12.0,
                        CYAN,
                    )
                    .nowrap(),
                )
                .child(button("chat-later", "+0.5s", false, |s| {
                    s.dispatch(json!({"command":"set_chat_delay","delay_ms":s.snapshot.settings.chat_delay_ms.saturating_add(500)}))
                })),
        )
        .child(wrapped_label(
            "A positive offset moves chat later on the source timeline. Search and both chat graphs use the same offset.",
            12.0,
            MUTED,
        ))
        .child(divider())
        .child(
            wrapped_label("LOCAL DEPENDENCIES", 10.0, CYAN)
                .font(TextStyle::new(10.0, 600.0).tracking(1.2)),
        )
        .child(wrapped_label(
            "Check installed tools and explicitly install optional helper packages into a managed Python 3.12 environment. Model weights are never downloaded here.",
            12.0,
            MUTED,
        ))
        .child(
            wrapped_mono(
                format!("Settings: {}", s.settings_path.display()),
                9.0,
                MUTED,
            )
            .key("settings-path"),
        );
    if let Some(install) = &s.dependency_install {
        content = content.child(wrapped_label(
            if install.cancelling {
                format!("Cancelling {} installation...", install.title)
            } else {
                format!("Installing {}...", install.title)
            },
            11.0,
            CYAN,
        ));
    }
    let check_label = if s.setup_check.is_some() {
        "Checking local setup..."
    } else if s.dependency_install.is_some() {
        "View dependency install..."
    } else {
        "Check local setup"
    };
    let footer = row()
        .w_full()
        .gap(12.0)
        .center_y()
        .justify_between()
        .child(row_label(
            "Inspect Python helpers and install optional dependency groups.",
            11.0,
            MUTED,
        ))
        .child(button(
            "check-setup",
            check_label,
            s.setup_busy(),
            State::check_setup,
        ));
    (content, footer)
}

struct InstallGroup {
    feature: &'static str,
    title: &'static str,
    action_label: &'static str,
    scope: String,
    ready: bool,
    status_label: String,
}

fn feature_ready(report: Option<&Value>, key: &str) -> bool {
    report
        .and_then(|report| report["features"][key]["ready"].as_bool())
        .unwrap_or(false)
}

fn detected_package_managers(report: Option<&Value>) -> Vec<&'static str> {
    let Some(managers) =
        report.and_then(|report| report["installer"]["package_managers"].as_object())
    else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for (key, name) in [("uv", "uv"), ("brew", "Homebrew"), ("winget", "winget")] {
        if managers.get(key).is_some_and(|value| !value.is_null()) {
            found.push(name);
        }
    }
    found
}

fn install_groups(report: Option<&Value>) -> Vec<InstallGroup> {
    let downloads_ready =
        feature_ready(report, "vod_download") && feature_ready(report, "replay_chat");
    let yamnet_ready = feature_ready(report, "yamnet");
    let parakeet_ready = feature_ready(report, "parakeet_python");
    let cohere_ready = feature_ready(report, "cohere_python");
    let python_supported = report
        .and_then(|report| report["installer"]["python_supported"].as_bool())
        .unwrap_or(false);
    let python_active = report
        .and_then(|report| report["installer"]["environment"]["active"].as_bool())
        .unwrap_or(false);
    let python_ready = python_supported && python_active;
    let ffmpeg_ready = feature_ready(report, "local_media") && feature_ready(report, "waveform");
    let python312_available = python_supported
        || report.is_some_and(|report| !report["installer"]["python312"].is_null());
    let tools_ready = ffmpeg_ready && python312_available;
    let managers = detected_package_managers(report);
    let needs_recovery = report.is_none() || !python_supported || !ffmpeg_ready;

    let status_for = |ready: bool| -> String {
        if report.is_none() {
            "NOT CHECKED".into()
        } else if ready {
            "INSTALLED".into()
        } else {
            "MISSING".into()
        }
    };

    let manager_detail = if managers.is_empty() {
        "No uv, Homebrew, or winget found; clicking shows manual steps.".to_string()
    } else {
        format!("Uses detected package manager: {}.", managers.join(", "))
    };
    let tools_group = InstallGroup {
        feature: "tools",
        title: "System tools (FFmpeg and Python 3.12)",
        action_label: "Install tools",
        scope: format!(
            "Installs FFmpeg, ffprobe, and Python 3.12 prerequisites when missing. {manager_detail}"
        ),
        ready: tools_ready,
        status_label: status_for(tools_ready),
    };
    let python_group = InstallGroup {
        feature: "python",
        title: "Managed Python 3.12 environment",
        action_label: "Setup Python 3.12",
        scope: "Creates and selects CliptIt Studio's managed Python 3.12 virtual environment without optional ML packages.".into(),
        ready: python_ready,
        status_label: if report.is_none() {
            "NOT CHECKED".into()
        } else if python_ready {
            "ACTIVE".into()
        } else if !python_supported {
            "RECOVERY NEEDED".into()
        } else {
            "NOT ACTIVE".into()
        },
    };
    let package_groups = vec![
        InstallGroup {
            feature: "downloads",
            title: "Download tools",
            action_label: "Install downloads",
            scope: "Installs yt-dlp and chat-downloader into the managed Python 3.12 environment for YouTube / Twitch VOD and replay chat. Does not download model weights.".into(),
            ready: downloads_ready,
            status_label: status_for(downloads_ready),
        },
        InstallGroup {
            feature: "yamnet",
            title: "YAMNet audio classes",
            action_label: "Install YAMNet",
            scope: "Installs TensorFlow, tensorflow-hub, numpy, and setuptools for local audio event classification. Does not download model weights.".into(),
            ready: yamnet_ready,
            status_label: status_for(yamnet_ready),
        },
        InstallGroup {
            feature: "parakeet",
            title: "Python Parakeet ASR (optional)",
            action_label: "Install Parakeet",
            scope: "Installs NeMo ASR and PyTorch for optional Python Parakeet transcription. Does not download model weights.".into(),
            ready: parakeet_ready,
            status_label: status_for(parakeet_ready),
        },
        InstallGroup {
            feature: "cohere",
            title: "Python Cohere ASR (optional)",
            action_label: "Install Cohere",
            scope: "Installs pinned Transformers, PyTorch, and audio packages for optional Python Cohere transcription. Does not download model weights.".into(),
            ready: cohere_ready,
            status_label: status_for(cohere_ready),
        },
    ];

    let mut groups = Vec::with_capacity(6);
    if needs_recovery {
        if !ffmpeg_ready || !python312_available || !managers.is_empty() {
            groups.push(tools_group);
        }
        groups.push(python_group);
        groups.extend(package_groups);
    } else {
        groups.extend(package_groups);
        groups.push(python_group);
        if !managers.is_empty() {
            groups.push(tools_group);
        }
    }
    groups
}

fn render_install_details(mut content: El, details: &Value) -> El {
    if let Some(manual_steps) = details["manual_steps"].as_array() {
        for (index, step) in manual_steps.iter().filter_map(Value::as_str).enumerate() {
            content = content.child(
                wrapped_label(format!("Manual step: {step}"), 11.0, AMBER)
                    .key(format!("install-manual-step-{index}")),
            );
        }
    }
    if let Some(notes) = details["notes"].as_array() {
        for (index, note) in notes.iter().filter_map(Value::as_str).enumerate() {
            content = content
                .child(wrapped_label(note, 11.0, MUTED).key(format!("install-note-{index}")));
        }
    }
    content
}

fn setup(s: &State) -> (El, El) {
    let mut content = col()
        .key("setup-content")
        .w_full()
        .min_w(0.0)
        .gap(12.0)
        .child(wrapped_label(
        "Checks installed tools and packages. Installs only the dependency group you click and does not load or download models.",
        12.0,
        MUTED,
    ));

    if let Some(install) = &s.dependency_install {
        content = content.child(
            row()
                .key("install-status-card")
                .w_full()
                .min_w(0.0)
                .padding(12.0)
                .gap(12.0)
                .center_y()
                .justify_between()
                .radius(4.0)
                .fill(c(SURFACE))
                .border(1.0, c(CYAN))
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(4.0)
                        .child(
                            wrapped_label(
                                if install.cancelling {
                                    format!("Cancelling {} installation...", install.title)
                                } else {
                                    format!("Installing {}...", install.title)
                                },
                                12.0,
                                CYAN,
                            )
                            .key("install-status"),
                        )
                        .child(wrapped_label(
                            "You can close this dialog and keep editing. Helper processes stop if you cancel or quit.",
                            11.0,
                            MUTED,
                        )),
                )
                .child(action_button(
                    "cancel-install",
                    if install.cancelling {
                        "Cancelling..."
                    } else {
                        "Cancel install"
                    },
                    false,
                    !install.cancelling,
                    State::cancel_dependency_install,
                )),
        );
    } else if let Some(notice) = &s.setup_notice {
        let (message, color) = match notice {
            SetupNotice::Complete(message) => (message.as_str(), CYAN),
            SetupNotice::Incomplete(message) => (message.as_str(), AMBER),
            SetupNotice::Cancelled(message) => (message.as_str(), MUTED),
        };
        content = content.child(wrapped_label(message, 12.0, color).key("install-status"));
    }

    if !s.setup_busy()
        && let Some(details) = s.install_details.as_ref().or_else(|| {
            s.setup_report
                .as_ref()
                .and_then(|report| report.get("install"))
        })
    {
        content = render_install_details(content, details);
    }

    if s.setup_check.is_some() {
        content = content.child(
            wrapped_label(
                "Checking local setup. You can close this dialog and keep editing.",
                12.0,
                CYAN,
            )
            .key("setup-status"),
        );
    } else if let Some(report) = &s.setup_report {
        content = content.child(
            wrapped_mono(
                format!(
                    "Python {}",
                    report["python"]["version"].as_str().unwrap_or("unknown")
                ),
                12.0,
                if report["installer"]["python_supported"].as_bool() == Some(false) {
                    AMBER
                } else {
                    CYAN
                },
            )
            .key("setup-status"),
        );
        if let Some(executable) = report["installer"]["selected_python"]
            .as_str()
            .or_else(|| report["python"]["executable"].as_str())
            .filter(|path| !path.is_empty())
        {
            content = content.child(
                wrapped_mono(format!("Environment: {executable}"), 10.0, MUTED)
                    .key("setup-python-path"),
            );
        }
        if let Some(recommendation) = report["installer"]["recommendation"]
            .as_str()
            .filter(|text| !text.is_empty())
        {
            content = content
                .child(wrapped_label(recommendation, 11.0, AMBER).key("setup-recommendation"));
        }
        for (key, title) in [
            ("local_media", "Local video import"),
            ("waveform", "Audio waveform"),
            ("vod_download", "YouTube / Twitch VOD"),
            ("replay_chat", "Replay chat"),
            ("native_transcription", "Native GGUF transcription"),
            ("parakeet_python", "Optional Python Parakeet"),
            ("cohere_python", "Optional Python Cohere"),
            ("yamnet", "YAMNet audio classes"),
        ] {
            let feature = &report["features"][key];
            let ready = feature["ready"].as_bool().unwrap_or(false);
            let missing = feature["missing"]
                .as_array()
                .map(|values| {
                    values
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            content = content.child(
                wrapped_label(
                    format!(
                        "{title}: {}",
                        if ready {
                            "Dependencies installed".to_string()
                        } else {
                            format!("Missing {missing}")
                        }
                    ),
                    12.0,
                    if ready { CYAN } else { ERROR_COLOR },
                )
                .key(format!("setup-feature-{key}")),
            );
        }
        content = content.child(
            wrapped_label(
                "Install the groups you need below. The app remembers its managed Python environment. Model files and inference need separate checks.",
                12.0,
                MUTED,
            )
            .key("setup-instructions"),
        );
    } else {
        content = content.child(
            wrapped_label(
                "No setup report is available. Check the error and the selected Python environment.",
                12.0,
                MUTED,
            )
            .key("setup-status"),
        );
    }

    let active_jobs = s
        .snapshot
        .jobs
        .iter()
        .filter(|job| {
            matches!(
                job.status,
                cliptit_core::JobStatus::Queued | cliptit_core::JobStatus::Running
            )
        })
        .count();
    let busy = s.setup_busy();
    let mut installs = col()
        .key("setup-install-groups")
        .w_full()
        .min_w(0.0)
        .gap(8.0)
        .child(divider())
        .child(
            wrapped_label("INSTALL DEPENDENCY GROUPS", 10.0, CYAN)
                .font(TextStyle::new(10.0, 600.0).tracking(1.2)),
        )
        .child(wrapped_label(
            "Explicitly install only the groups you need. Downloads and Python extras install into the managed Python 3.12 environment; model weights stay untouched.",
            11.0,
            MUTED,
        ));
    if active_jobs > 0 {
        installs = installs.child(wrapped_label(
            format!(
                "{active_jobs} active analysis job(s) are running. Wait for or cancel them before installing dependencies."
            ),
            11.0,
            AMBER,
        ));
    }
    for group in install_groups(s.setup_report.as_ref()) {
        let is_running_this = s
            .dependency_install
            .as_ref()
            .is_some_and(|install| install.feature == group.feature);
        let button_title = if is_running_this {
            "Installing..."
        } else if group.ready {
            "Reinstall"
        } else {
            group.action_label
        };
        let status_color = if group.ready { CYAN } else { AMBER };
        let feature = group.feature;
        let title = group.title;
        installs = installs.child(
            row()
                .key(format!("install-row-{feature}"))
                .w_full()
                .min_w(0.0)
                .padding(10.0)
                .gap(12.0)
                .items_start()
                .justify_between()
                .radius(4.0)
                .fill(c(SURFACE))
                .border(1.0, c(if is_running_this { CYAN } else { LINE }))
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(4.0)
                        .child(
                            row()
                                .w_full()
                                .flex_wrap()
                                .gap(8.0)
                                .center_y()
                                .child(
                                    label(title, 12.0, INK)
                                        .font(TextStyle::new(12.0, 550.0))
                                        .wrap_anywhere()
                                        .min_w(0.0),
                                )
                                .child(mono(group.status_label, 9.0, status_color).nowrap()),
                        )
                        .child(
                            wrapped_label(group.scope, 11.0, MUTED)
                                .key(format!("install-scope-{feature}")),
                        ),
                )
                .child(action_button(
                    format!("install-{feature}"),
                    button_title,
                    !group.ready && !busy,
                    !busy && active_jobs == 0,
                    move |s| s.install_dependencies(feature, title),
                )),
        );
    }
    content = content.child(installs);

    let footer = row()
        .w_full()
        .flex_wrap()
        .gap(8.0)
        .center_y()
        .justify_between()
        .child(button("setup-back", "Back to settings", false, |s| {
            s.dialog = Some(Dialog::Settings)
        }))
        .child(action_button(
            "setup-recheck",
            if s.setup_check.is_some() {
                "Checking..."
            } else {
                "Re-check setup"
            },
            false,
            !busy,
            State::check_setup,
        ));
    (content, footer)
}
