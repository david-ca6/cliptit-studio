use super::*;
use rune::text_input;

pub(super) fn view(s: &State, kind: Dialog, width: f32, height: f32) -> El {
    let content = match kind {
        Dialog::Import => import(s),
        Dialog::Settings => settings(s),
        Dialog::Setup => setup(s),
    };
    el().key("dialog-overlay")
        .absolute(0.0, 0.0)
        .size(width, height)
        .fill(c("#000000").alpha(0.65))
        .center()
        .child(
            col()
                .key("dialog")
                .role("dialog")
                .modal(false, |s: &mut State| s.dialog = None)
                .label(match kind {
                    Dialog::Import => "Import and analyze source",
                    Dialog::Settings => "Settings",
                    Dialog::Setup => "Local setup check",
                })
                .w(650.0)
                .padding(24.0)
                .gap(18.0)
                .radius(8.0)
                .fill(c(PANEL))
                .border(1.0, c(LINE))
                .child(
                    row()
                        .w_full()
                        .justify_between()
                        .center_y()
                        .child(
                            label(
                                match kind {
                                    Dialog::Import => "Import and analyze",
                                    Dialog::Settings => "Workspace settings",
                                    Dialog::Setup => "Local setup check",
                                },
                                22.0,
                                INK,
                            )
                            .font(TextStyle::new(22.0, 550.0)),
                        )
                        .child(button("close-dialog", "Close", false, |s| s.dialog = None)),
                )
                .child(content)
                .child(if let Some(error) = &s.error {
                    label(error, 11.0, "#f09b95")
                } else {
                    el()
                }),
        )
}

fn import(s: &State) -> El {
    let mut actions = row().w_full().flex_wrap().gap(6.0);
    for action in [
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
                }
                s.import_action = action;
                s.error = None;
            },
        ));
    }
    let placeholder = match s.import_action {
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
        .w_full()
        .gap(16.0)
        .child(label(
            "Bring the source and its evidence onto one timeline.",
            12.0,
            MUTED,
        ))
        .child(actions)
        .child(label("SOURCE URL OR FILE PATH", 10.0, MUTED))
        .child(input);
    if s.import_action == "Transcribe" {
        let mut models = row().gap(6.0);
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
        content=content.child(label("TRANSCRIPTION MODEL",10.0,MUTED)).child(models)
            .child(label("Model file / cache path (optional for Python adapters)",11.0,MUTED))
            .child(text_input(&s.model_path,TextStyle::new(12.0,450.0)).key("model-path").label("Local model path").single_line()
                .placeholder("Local model directory or GGUF file",c(MUTED)).w_full().h(36.0).px(10.0).fill(c(BG)).radius(4.0).border(1.0,c(LINE)).on_edit(|s: &mut State| &mut s.model_path))
            .child(label("Local GGUF files run through the native helper. Python model adapters need their inference packages. Download is off unless you enable it below.",11.0,MUTED));
    } else if s.import_action == "Audio classes" {
        content=content.child(label("Local YAMNet SavedModel directory (optional)",11.0,MUTED))
            .child(text_input(&s.model_path,TextStyle::new(12.0,450.0)).key("model-path").label("Local YAMNet SavedModel path").single_line()
                .placeholder("Local SavedModel path, or enable download below",c(MUTED)).w_full().h(36.0).px(10.0).fill(c(BG)).radius(4.0).border(1.0,c(LINE)).on_edit(|s: &mut State| &mut s.model_path))
            .child(label("Runs Google YAMNet locally. TensorFlow and tensorflow-hub must be installed. Class colors show model evidence.",12.0,MUTED));
    } else if matches!(s.import_action, "YouTube / Twitch VOD" | "Replay chat") {
        content=content.child(label("Downloads use optional yt-dlp or chat-downloader tools. Replay availability depends on the source. Downloads run as cancellable background jobs.",12.0,MUTED));
    }
    if matches!(s.import_action, "Transcribe" | "Audio classes") {
        content = content.child(
            row()
                .w_full()
                .justify_between()
                .center_y()
                .child(label(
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
    content.child(
        row()
            .w_full()
            .justify_between()
            .center_y()
            .child(label("Jobs report results in the inspector.", 11.0, MUTED))
            .child(button(
                "run-import",
                if s.import_action == "Save project" {
                    "Save project"
                } else {
                    "Run action"
                },
                true,
                run_action,
            )),
    )
}

fn run_action(s: &mut State) {
    let input = s.input.text.trim().to_string();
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
    s.dispatch(command);
    if s.error.is_none() {
        s.dialog = None;
        s.notice = "Action accepted. Save the project to keep imported analysis.".into();
    }
}

fn settings(s: &State) -> El {
    let enabled = s.snapshot.settings.scripting_api_enabled;
    let endpoint = s
        .server
        .as_ref()
        .map(|server| server.discovery().url.clone())
        .unwrap_or_else(|| "Stopped".into());
    col().w_full().gap(18.0)
        .child(label("SCRIPTING API",10.0,CYAN).font(TextStyle::new(10.0,600.0).tracking(1.2)))
        .child(label("The API gives scripts and agents the same commands as the editor. It binds to 127.0.0.1 and requires a fresh bearer token at each start.",13.0,INK))
        .child(row().w_full().justify_between().center_y().child(label("Start the API at every launch",13.0,INK))
            .child(button("permanent-api",if enabled {"Enabled"} else {"Disabled"},enabled,|s| {
                let mut settings=s.snapshot.settings.clone();settings.scripting_api_enabled = !settings.scripting_api_enabled;
                s.dispatch(json!({"command":"update_settings","settings":settings}));
            })))
        .child(mono(format!("Current endpoint: {endpoint}"),11.0,MUTED))
        .child(label("The top bar API button changes only this session. CLI: --headless --scripting-api. The port and token are printed to stdout.",12.0,MUTED))
        .child(divider())
        .child(label("TIMELINE SYNC",10.0,CYAN).font(TextStyle::new(10.0,600.0).tracking(1.2)))
        .child(row().w_full().justify_between().center_y().child(label("Follow the playhead in text lists",13.0,INK))
            .child(button("settings-follow",if s.snapshot.settings.follow_playhead {"On"} else {"Off"},s.snapshot.settings.follow_playhead,State::toggle_follow)))
        .child(row().w_full().gap(10.0).center_y().child(label("Chat offset",13.0,INK).grow(1.0))
            .child(button("chat-earlier","-0.5s",false,|s|s.dispatch(json!({"command":"set_chat_delay","delay_ms":s.snapshot.settings.chat_delay_ms.saturating_sub(500)}))))
            .child(mono(format!("{:+.1}s",s.snapshot.settings.chat_delay_ms as f64/1000.0),12.0,CYAN))
            .child(button("chat-later","+0.5s",false,|s|s.dispatch(json!({"command":"set_chat_delay","delay_ms":s.snapshot.settings.chat_delay_ms.saturating_add(500)})))))
        .child(label("A positive offset moves chat later on the source timeline. Search and both chat graphs use the same offset.",12.0,MUTED))
        .child(divider()).child(mono(format!("Settings: {}",s.settings_path.display()),9.0,MUTED))
        .child(button("check-setup","Check local setup",false,State::check_setup))
}

fn setup(s: &State) -> El {
    let mut content = col().w_full().gap(12.0).child(label(
        "Checks installed tools and packages. It does not load or download models.",
        12.0,
        MUTED,
    ));
    if let Some(report) = &s.setup_report {
        content = content.child(mono(
            format!(
                "Python {}",
                report["python"]["version"].as_str().unwrap_or("unknown")
            ),
            12.0,
            CYAN,
        ));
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
            content = content.child(label(
                format!(
                    "{title}: {}",
                    if ready {
                        "Dependencies installed".to_string()
                    } else {
                        format!("Missing {missing}")
                    }
                ),
                12.0,
                if ready { CYAN } else { "#f09b95" },
            ));
        }
        content=content.child(label("Use Python 3.12 and install the required helper extras. Set CLIPTIT_PYTHON before launching the app. Model weights and actual inference need separate checks. See README setup instructions.",12.0,MUTED));
    } else {
        content = content.child(label(
            "No setup report is available. Check the error and the selected Python environment.",
            12.0,
            MUTED,
        ));
    }
    content.child(button("setup-back", "Back to settings", false, |s| {
        s.dialog = Some(Dialog::Settings)
    }))
}
