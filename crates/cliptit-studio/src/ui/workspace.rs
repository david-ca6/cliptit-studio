use super::*;
use rune::{Shape, SurfaceFit};

const HEADER_BG: &str = "#14181d";
const MONITOR_BG: &str = "#090c10";
const QUIET: &str = "#64717f";
const ERROR: &str = "#f09b95";

fn progress_summary(progress: &cliptit_core::JobProgress) -> String {
    use cliptit_core::JobPhase;
    let phase = match progress.phase {
        JobPhase::Starting => "Starting helper",
        JobPhase::Download => "Downloading source",
        JobPhase::LoadModel => "Loading model",
        JobPhase::Decode => "Decoding audio",
        JobPhase::Transcribe => "Transcribing audio",
        JobPhase::Classify => "Classifying audio",
        JobPhase::Chat => "Reading replay chat",
        JobPhase::PlaybackProxy => "Preparing video preview",
        JobPhase::Finalize => "Writing result",
    };
    let mut text = match (progress.processed_ms, progress.duration_ms) {
        (Some(ms), Some(total)) => format!("{phase}: {} / {}", format_time(ms), format_time(total)),
        (Some(ms), None) => format!("{phase}: {}", format_time(ms)),
        (None, _) => format!("{phase} (indeterminate)"),
    };
    if let Some(count) = progress.messages {
        text.push_str(&format!("; {count} messages"));
    }
    if let Some(count) = progress.chunks_processed {
        text.push_str(&format!("; {count} chunks complete"));
    }
    text
}

fn diagnostic_summary(diagnostics: &str) -> String {
    for line in diagnostics.lines().rev() {
        if let Ok(value) = serde_json::from_str::<Value>(line) {
            if let Some(message) = value["message"].as_str() {
                return message.chars().take(400).collect();
            }
            if let Some(ms) = value
                .get("processed_ms")
                .or_else(|| value.get("decoded_ms"))
                .and_then(Value::as_u64)
            {
                return format!("Processed {}", format_time(ms));
            }
            if let Some(phase) = value["phase"].as_str() {
                return match phase {
                    "download" => "Downloading source",
                    "playback_proxy" => "Preparing video preview",
                    "load_model" => "Loading model",
                    _ => "Working",
                }
                .into();
            }
        } else if !line.trim().is_empty() {
            return line.chars().take(400).collect();
        }
    }
    String::new()
}

fn brand_mark() -> El {
    let shape = Shape::new()
        .stroke(
            vec![
                [2.0, 2.0],
                [22.0, 2.0],
                [22.0, 22.0],
                [2.0, 22.0],
                [2.0, 2.0],
            ],
            1.2,
            c("#50606c"),
        )
        .fill(
            vec![[5.0, 5.0], [8.0, 5.0], [8.0, 19.0], [5.0, 19.0]],
            c(CYAN),
        )
        .stroke(vec![[12.0, 8.0], [19.0, 8.0]], 1.2, c(MUTED))
        .stroke(vec![[12.0, 12.0], [19.0, 12.0]], 1.2, c(MUTED))
        .stroke(vec![[12.0, 16.0], [17.0, 16.0]], 1.2, c(AMBER));
    el().size(24.0, 24.0).shape(shape)
}

fn badge(title: &str, color: &str) -> El {
    el().h(22.0)
        .px(8.0)
        .center_y()
        .radius(3.0)
        .fill(c(color).alpha(0.06))
        .border(1.0, c(color).alpha(0.22))
        .child(label(title, 8.0, color).font(TextStyle::new(8.0, 650.0).tracking(1.1)))
}

fn monitor_icon() -> El {
    let guide = c("#4c5b67");
    let shape = Shape::new()
        .stroke(vec![[2.0, 12.0], [2.0, 2.0], [14.0, 2.0]], 1.3, guide)
        .stroke(vec![[58.0, 2.0], [70.0, 2.0], [70.0, 12.0]], 1.3, guide)
        .stroke(vec![[2.0, 36.0], [2.0, 46.0], [14.0, 46.0]], 1.3, guide)
        .stroke(vec![[58.0, 46.0], [70.0, 46.0], [70.0, 36.0]], 1.3, guide)
        .stroke(vec![[14.0, 24.0], [58.0, 24.0]], 1.0, c("#26323b"))
        .fill(vec![[31.0, 17.0], [31.0, 31.0], [43.0, 24.0]], c(CYAN))
        .stroke(vec![[54.0, 18.0], [54.0, 30.0]], 2.0, c(AMBER));
    el().size(72.0, 48.0).shape(shape)
}

fn monitor_guides(width: f32, height: f32) -> El {
    let left = ((width - 470.0) / 2.0).max(18.0);
    let top = ((height - 246.0) / 2.0).max(42.0);
    let right = left + 470.0;
    let bottom = top + 246.0;
    let color = c("#1b252d");
    let shape = Shape::new()
        .stroke(
            vec![[left, top + 18.0], [left, top], [left + 18.0, top]],
            1.0,
            color,
        )
        .stroke(
            vec![[right - 18.0, top], [right, top], [right, top + 18.0]],
            1.0,
            color,
        )
        .stroke(
            vec![[left, bottom - 18.0], [left, bottom], [left + 18.0, bottom]],
            1.0,
            color,
        )
        .stroke(
            vec![
                [right - 18.0, bottom],
                [right, bottom],
                [right, bottom - 18.0],
            ],
            1.0,
            color,
        );
    el().w(width).h(height).shape(shape).absolute(0.0, 0.0)
}

fn inspector_heading(title: &str, detail: String, color: &str) -> El {
    row()
        .w_full()
        .gap(6.0)
        .center_y()
        .justify_between()
        .child(
            label(title, 9.0, MUTED)
                .font(TextStyle::new(9.0, 650.0).tracking(1.2))
                .truncate()
                .min_w(0.0),
        )
        .child(mono(detail, 8.0, color).truncate())
}

fn source_metric(name: &str, value: String) -> El {
    row()
        .w_full()
        .min_h(25.0)
        .gap(6.0)
        .center_y()
        .justify_between()
        .border_sides([0.0, 0.0, 1.0, 0.0], c("#232a32"))
        .child(label(name, 9.0, MUTED).truncate().min_w(0.0))
        .child(mono(value, 10.0, INK).truncate())
}

pub(super) fn topbar(s: &State, width: f32) -> El {
    row()
        .w_full()
        .h(52.0)
        .pl(86.0)
        .pr(16.0)
        .center_y()
        .gap(10.0)
        .fill(c(HEADER_BG))
        .border_sides([0.0, 0.0, 1.0, 0.0], c("#303840"))
        .child(brand_mark())
        .child(
            row()
                .gap(6.0)
                .center_y()
                .child(label("CLIPTIT", 15.0, INK).font(TextStyle::new(15.0, 700.0).tracking(1.4)))
                .child(label("STUDIO", 9.0, CYAN).font(TextStyle::new(9.0, 600.0).tracking(1.7))),
        )
        .child(el().w(1.0).h(20.0).fill(c(LINE)))
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(label("PROJECT", 8.0, QUIET).font(TextStyle::new(8.0, 600.0).tracking(1.2)))
                .child(
                    label(s.snapshot.project.title.clone(), 11.0, INK)
                        .key("topbar-project-title")
                        .help_when_truncated(s.snapshot.project.title.clone())
                        .truncate()
                        .w_full(),
                ),
        )
        .child(if s.snapshot.project.is_demo {
            badge("SYNTHETIC DEMO", AMBER)
        } else {
            el()
        })
        .child(if s.snapshot.dirty {
            badge("UNSAVED", AMBER).key("unsaved-badge")
        } else {
            el()
        })
        .child(button(
            "import",
            if width > 1250.0 {
                "+ Import source"
            } else {
                "+ Import"
            },
            true,
            |s| {
                s.dialog = Some(Dialog::Import);
            },
        ))
        .child(button(
            "scripting-api",
            if s.server.is_some() {
                "API ON"
            } else {
                "API OFF"
            },
            s.server.is_some(),
            State::toggle_api,
        ))
        .child(button(
            "settings",
            "Settings",
            s.dialog == Some(Dialog::Settings),
            |s| s.dialog = Some(Dialog::Settings),
        ))
}

pub(super) fn viewer(s: &State, width: f32, height: f32) -> El {
    let screen_height = (height - 92.0).max(0.0);
    let preview_error = s.preview.error();
    let monitor_detail = if preview_error.is_some() {
        "PREVIEW FAILED"
    } else if s.player.is_some() {
        "FIT / SOURCE"
    } else if s.snapshot.project.is_demo {
        "SYNTHETIC / NO VIDEO"
    } else {
        "NO VIDEO ATTACHED"
    };
    let header = row()
        .w_full()
        .h(36.0)
        .px(16.0)
        .gap(8.0)
        .center_y()
        .fill(c(HEADER_BG))
        .child(
            el().size(5.0, 5.0)
                .radius(1.0)
                .fill(c(if preview_error.is_some() {
                    ERROR
                } else if s.player.is_some() {
                    CYAN
                } else {
                    QUIET
                })),
        )
        .child(label("SOURCE MONITOR", 10.0, INK).font(TextStyle::new(10.0, 600.0).tracking(1.2)))
        .child(el().grow(1.0).min_w(0.0))
        .child(
            mono(
                monitor_detail,
                9.0,
                if preview_error.is_some() {
                    ERROR
                } else if s.snapshot.project.is_demo && s.player.is_none() {
                    AMBER
                } else {
                    MUTED
                },
            )
            .truncate(),
        );
    let mut screen = el()
        .key("video-viewer")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .fill(c(MONITOR_BG))
        .clip_soft(0.0);
    if let Some(error) = preview_error {
        screen = screen.child(
            col()
                .w_full()
                .h_full()
                .center()
                .px(24.0)
                .gap(10.0)
                .child(
                    mono("SOURCE MONITOR / PREVIEW UNAVAILABLE", 9.0, ERROR)
                        .font(TextStyle::new(9.0, 600.0).mono().tracking(1.0))
                        .wrap_anywhere()
                        .w((width - 48.0).max(1.0))
                        .align(rune::Align::Center),
                )
                .child(
                    label("Video preview could not open", 18.0, INK)
                        .font(TextStyle::new(18.0, 520.0))
                        .wrap_anywhere()
                        .w((width - 48.0).max(1.0))
                        .align(rune::Align::Center),
                )
                .child(
                    label(error, 11.0, MUTED)
                        .key("video-preview-error")
                        .wrap_anywhere()
                        .w((width - 64.0).max(1.0))
                        .align(rune::Align::Center),
                )
                .child(el().h(6.0))
                .child(button("viewer-import", "Import a source", true, |s| {
                    s.dialog = Some(Dialog::Import);
                })),
        );
    } else if let Some(player) = &s.player {
        screen = screen.video(player, SurfaceFit::Fit);
    } else {
        if width > 540.0 && screen_height > 320.0 {
            screen = screen.child(monitor_guides(width, screen_height));
        }
        if width > 450.0 && screen_height > 240.0 {
            screen = screen
                .child(mono("INPUT 01 / SOURCE", 8.0, QUIET).absolute(18.0, 16.0))
                .child(
                    mono("SOURCE-RELATIVE TIMECODE", 8.0, "#4e5a66")
                        .absolute(18.0, screen_height - 28.0),
                )
                .child(mono("FIT", 8.0, QUIET).absolute(width - 36.0, screen_height - 28.0));
        }
        screen = screen.child(
            col()
                .w_full()
                .h_full()
                .center()
                .child(monitor_icon())
                .child(el().h(18.0))
                .child(
                    mono(
                        if s.snapshot.project.is_demo {
                            "SYNTHETIC ANALYSIS / PICTURE OFFLINE"
                        } else {
                            "SOURCE MONITOR / READY FOR IMPORT"
                        },
                        9.0,
                        if s.snapshot.project.is_demo {
                            AMBER
                        } else {
                            CYAN
                        },
                    )
                    .font(TextStyle::new(9.0, 550.0).mono().tracking(1.0))
                    .wrap_anywhere()
                    .w((width - 40.0).max(1.0))
                    .align(rune::Align::Center),
                )
                .child(el().h(10.0))
                .child(
                    label(
                        if s.snapshot.project.is_demo {
                            "Review the timeline. Find the moment."
                        } else {
                            "Find the moment. Make the clip."
                        },
                        22.0,
                        INK,
                    )
                    .font(TextStyle::new(22.0, 520.0))
                    .wrap_anywhere()
                    .w((width - 40.0).max(1.0))
                    .align(rune::Align::Center),
                )
                .child(el().h(9.0))
                .child(
                    label(
                        if s.snapshot.project.is_demo {
                            "Demo analysis is loaded. Import a VOD to preview video."
                        } else {
                            "Import a local VOD, or start with a YouTube or Twitch link."
                        },
                        12.0,
                        MUTED,
                    )
                    .wrap_anywhere()
                    .w((width - 40.0).max(1.0))
                    .align(rune::Align::Center),
                )
                .child(el().h(22.0))
                .child(
                    row()
                        .center_y()
                        .gap(12.0)
                        .child(button("viewer-import", "Import a source", true, |s| {
                            s.dialog = Some(Dialog::Import);
                        }))
                        .child(mono("CMD + O", 9.0, QUIET)),
                ),
        );
    }
    let time = s.snapshot.transport.position_ms;
    let playing = s.snapshot.transport.playing;
    col()
        .w(width)
        .h(height)
        .min_h(0.0)
        .fill(c(BG))
        .child(header)
        .child(screen)
        .child(
            row()
                .w_full()
                .h(56.0)
                .px(16.0)
                .center_y()
                .gap(8.0)
                .fill(c(HEADER_BG))
                .border_sides([1.0, 0.0, 0.0, 0.0], c("#303840"))
                .child(el().w(2.0).h(28.0).fill(c(CYAN)))
                .child(el().w(6.0))
                .child(
                    col()
                        .min_w(0.0)
                        .gap(3.0)
                        .child(
                            label("PLAYHEAD", 8.0, QUIET)
                                .font(TextStyle::new(8.0, 600.0).tracking(1.2)),
                        )
                        .child(
                            row()
                                .center_y()
                                .gap(7.0)
                                .child(
                                    mono(format_time(time), if width<560.0 {16.0} else {18.0}, CYAN)
                                        .font(TextStyle::new(if width<560.0 {16.0} else {18.0}, 550.0).mono()),
                                )
                                .child(if width>=560.0 {mono(
                                    format!("/ {}", format_time(s.snapshot.project.duration_ms)),
                                    10.0,
                                    MUTED,
                                )} else {el()}),
                        ),
                )
                .child(el().grow(1.0))
                .child(if width > 700.0 {
                    mono("SPACE  PLAY / PAUSE", 8.0, QUIET)
                } else {
                    el()
                })
                .child(button("seek-back", "-5s", false, |s| {
                    s.seek(s.snapshot.transport.position_ms.saturating_sub(5_000))
                }))
                .child(
                    button("play", if playing { "Pause" } else { "Play" }, playing, |s| {
                        s.dispatch(json!({"command":"toggle_play"}))
                    })
                    .px(14.0),
                )
                .child(button("seek-forward", "+5s", false, |s| {
                    s.seek(s.snapshot.transport.position_ms.saturating_add(5_000))
                }))
                .child(el().w(1.0).h(20.0).fill(c(LINE)))
                .child(button(
                    "playback-rate",
                    &format!("{}x", s.snapshot.transport.rate),
                    false,
                    |s| {
                        let rate = s.snapshot.transport.rate;
                        s.dispatch(json!({"command":"set_rate", "rate":if rate < 1.5 {1.5} else if rate < 2.0 {2.0} else {1.0}}));
                    },
                )),
        )
}

pub(super) fn inspector(s: &State, width: f32, height: f32) -> El {
    let p = &s.snapshot.project;
    let mut source = col()
        .w_full()
        .min_w(0.0)
        .gap(10.0)
        .child(inspector_heading(
            "SOURCE",
            if p.media_path.is_some() {
                "MEDIA ATTACHED".into()
            } else {
                "NO MEDIA".into()
            },
            if p.media_path.is_some() { CYAN } else { QUIET },
        ))
        .child(wrapped_label("Source overview", 15.0, INK).font(TextStyle::new(15.0, 560.0)))
        .child(wrapped_label(
            "Evidence on the source timeline.",
            10.0,
            MUTED,
        ));
    for (name, value) in [
        ("DURATION", format_time(p.duration_ms)),
        ("TRANSCRIPT", format!("{} passages", p.transcript.len())),
        ("CHAT", format!("{} messages", p.chat.len())),
        (
            "AUDIO EVENTS",
            format!("{} intervals", p.classifications.len()),
        ),
    ] {
        source = source.child(source_metric(name, value));
    }

    let mut markers = col()
        .w_full()
        .min_w(0.0)
        .gap(10.0)
        .child(inspector_heading(
            "MARKERS",
            format!("{:02}", p.markers.len()),
            AMBER,
        ))
        .child(
            button_tx("add-marker", "+ Marker at playhead", false, |s, tx| {
                transport_keys::release(s);
                markers::open_new(s, tx);
            })
            .disabled(p.duration_ms == 0),
        );
    if let Some(start) = s.marker_in {
        markers = markers.child(wrapped_mono(
            format!("IN {} / O ADDS RANGE / M LABELS IT", format_time(start)),
            8.0,
            AMBER,
        ));
    } else if p.markers.is_empty() {
        markers = markers.child(
            col()
                .w_full()
                .min_w(0.0)
                .gap(4.0)
                .child(wrapped_label(
                    "Select the timeline, then press M for a marker at the playhead.",
                    10.0,
                    MUTED,
                ))
                .child(wrapped_label("I / O marks a source range.", 10.0, MUTED)),
        );
    }
    for marker in &p.markers {
        let at = marker.start_ms;
        let id = marker.id.clone();
        let edit_id = marker.id.clone();
        let unlabeled = marker.label.trim().is_empty();
        markers = markers.child(
            row()
                .key(format!("marker-row-{id}"))
                .w_full()
                .gap(8.0)
                .center_y()
                .child(
                    el().w(if marker.is_point() { 6.0 } else { 2.0 })
                        .h(if marker.is_point() { 6.0 } else { 30.0 })
                        .radius(if marker.is_point() { 3.0 } else { 0.0 })
                        .fill(markers::marker_color(marker).alpha(0.85)),
                )
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(4.0)
                        .on_press(move |s: &mut State| s.seek(at))
                        .child(
                            label(
                                markers::display_label(marker),
                                11.0,
                                if unlabeled { MUTED } else { INK },
                            )
                            .key(format!("marker-label-{id}"))
                            .truncate()
                            .w_full(),
                        )
                        .child(
                            mono(
                                markers::time_text(marker.start_ms, marker.end_ms),
                                9.0,
                                AMBER,
                            )
                            .truncate()
                            .w_full(),
                        ),
                )
                .child(button_tx(
                    format!("edit-marker-{id}"),
                    "Edit",
                    false,
                    move |s, tx| markers::open_edit(s, &edit_id, tx),
                ))
                .child(button(format!("delete-{id}"), "x", false, move |s| {
                    s.dispatch(json!({"command":"delete_marker","id":id}))
                })),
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
    let mut jobs = col().w_full().min_w(0.0).gap(10.0).child(inspector_heading(
        "JOBS",
        if active_jobs == 0 {
            "IDLE".into()
        } else {
            format!("{active_jobs} ACTIVE")
        },
        if active_jobs == 0 { QUIET } else { CYAN },
    ));
    if s.snapshot.jobs.is_empty() {
        jobs = jobs.child(wrapped_label("No source jobs have run.", 10.0, MUTED));
    }
    for job in s.snapshot.jobs.iter().rev().take(4) {
        let info = serde_json::to_value(job).unwrap_or_default();
        let id = info["id"].as_str().unwrap_or("").to_string();
        let status_color = match job.status {
            cliptit_core::JobStatus::Failed => ERROR,
            cliptit_core::JobStatus::Queued => AMBER,
            cliptit_core::JobStatus::Running => CYAN,
            _ => MUTED,
        };
        let detail = diagnostic_summary(&job.diagnostics);
        let message = job
            .error
            .as_ref()
            .map(|error| error.message.clone())
            .or_else(|| {
                job.chat_result
                    .as_ref()
                    .map(cliptit_core::ChatResult::summary)
            })
            .or_else(|| {
                if matches!(
                    job.status,
                    cliptit_core::JobStatus::Queued | cliptit_core::JobStatus::Running
                ) {
                    job.progress.as_ref().map(progress_summary)
                } else {
                    None
                }
            })
            .unwrap_or_else(|| detail.clone());
        let mut item = col()
            .w_full()
            .min_w(0.0)
            .gap(6.0)
            .child(
                row()
                    .w_full()
                    .gap(6.0)
                    .center_y()
                    .justify_between()
                    .child(
                        label(info["operation"].as_str().unwrap_or("Job"), 10.0, INK)
                            .truncate()
                            .grow(1.0)
                            .min_w(0.0),
                    )
                    .child(mono(
                        info["status"]
                            .as_str()
                            .unwrap_or("pending")
                            .to_ascii_uppercase(),
                        8.0,
                        status_color,
                    )),
            )
            .child(
                wrapped_label(
                    message.clone(),
                    10.0,
                    if job.error.is_some() { ERROR } else { MUTED },
                )
                .key(format!("job-message-{id}")),
            );
        if (job.error.is_some()
            || matches!(
                job.status,
                cliptit_core::JobStatus::Queued | cliptit_core::JobStatus::Running
            ))
            && !detail.is_empty()
            && message != detail
        {
            item = item.child(wrapped_label(detail, 10.0, MUTED).key(format!("job-detail-{id}")));
        }
        if matches!(
            job.status,
            cliptit_core::JobStatus::Queued | cliptit_core::JobStatus::Running
        ) {
            item = item.child(button(
                format!("cancel-{id}"),
                "Cancel job",
                false,
                move |s| s.dispatch(json!({"command":"cancel_job","id":id})),
            ));
        }
        jobs = jobs.child(item);
    }

    let body = col()
        .w_full()
        .min_w(0.0)
        .gap(18.0)
        .padding(14.0)
        .child(source)
        .child(divider())
        .child(markers)
        .child(divider())
        .child(jobs);
    col()
        .key("inspector")
        .w(width)
        .h(height)
        .fill(c(PANEL))
        .border_sides([0.0, 0.0, 0.0, 1.0], c("#303840"))
        .child(section("INSPECTOR", "SOURCE / EDIT"))
        .child(
            body.scroll(rune::ScrollSpec::default())
                .grow(1.0)
                .min_h(0.0),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    #[test]
    fn inspector_shows_indeterminate_loading_and_preserved_empty_chat_summary() {
        let mut state = State::from_boot(Boot {
            engine: Engine::demo(),
            server: None,
            settings_path: PathBuf::from("unused-progress-test-settings.json"),
            startup_error: None,
        });
        state.snapshot.jobs = serde_json::from_value(json!([
            {"id":"loading","source_id":"demo","operation":"transcribe","status":"running","started_at_ms":0,
             "finished_at_ms":null,"diagnostics":"ggml: loading local weights","error":null,"artifact_path":null,
             "progress":{"phase":"load_model","processed_ms":null,"duration_ms":null,"messages":null,"chunks_processed":0}},
            {"id":"finished","source_id":"demo","operation":"transcribe","status":"succeeded","started_at_ms":0,
             "finished_at_ms":1,"diagnostics":"Transcript imported","error":null,"artifact_path":null,
             "progress":{"phase":"finalize","processed_ms":600000,"duration_ms":600000,"messages":null,"chunks_processed":22}},
            {"id":"chat","source_id":"demo","operation":"download_chat","status":"succeeded","started_at_ms":0,
             "finished_at_ms":1,"diagnostics":"","error":null,"artifact_path":null,
             "chat_result":{"availability":"outside_source","message_count":0,"skipped_outside_source":12,"existing_chat_preserved":true}}
        ])).unwrap();
        let mut runtime = Runtime::new(
            state,
            |s, _| inspector(s, 360.0, 900.0),
            (360.0, 900.0),
            Env::new(true, 1.0),
        );
        runtime.frame(0.0);
        let text = runtime
            .elements()
            .into_iter()
            .filter_map(|element| element.text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Loading model (indeterminate)"));
        assert!(!text.contains('%'));
        assert!(text.contains("ggml: loading local weights"));
        assert!(text.contains("Skipped 12 outside the source"));
        assert!(text.contains("Existing chat was kept"));
        assert!(text.contains("Transcript imported"));
        assert!(!text.contains("Writing result"));
        assert!(runtime.find("cancel-loading").is_some());
        assert!(runtime.find("cancel-chat").is_none());
        assert!(runtime.find("cancel-finished").is_none());
    }
}
