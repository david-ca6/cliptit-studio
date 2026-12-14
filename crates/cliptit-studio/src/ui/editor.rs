//! The UI owns segment focus, the viewport and pending drags.
//! The engine owns In/Out, playback, edit history and the persisted sequence.
use super::*;
use cliptit_core::{EditAction as Edit, EditorCommand as Op, Parameter, Segment, Sequence, TRACKS};
use rune::{Drag, Phase, Shape};

mod caption_fonts;
mod caption_preview;
pub(super) mod captions;
mod inspector;
mod lanes;

const FOCUS: &str = "edit-workspace";
const LANE_COLORS: [&str; TRACKS] = [CYAN, "#a6acff", AMBER];

#[derive(Default)]
pub(super) struct Workspace {
    pub(super) notice: Option<&'static str>,
    captions: captions::Panel,
    clip: Option<String>,
    // Index the source bin once per project revision, never per clock sample.
    clips: Vec<usize>,
    live: PlaybackDisplay,
    selected: Option<String>,
    track: usize,
    // None fits the sequence. Otherwise the viewport follows the playhead.
    span: Option<u64>,
    start: u64,
    drag: Option<lanes::DropTarget>,
    grab_version: Option<u64>,
    slider: Option<(String, f32)>,
    slider_target: Option<(String, u64)>,
}

impl Workspace {
    pub(super) fn needs_index(&self) -> bool {
        self.clips.is_empty()
    }
}

struct PlaybackDisplay {
    time: rune::LiveText,
    head: rune::Live<[f32; 2]>,
    width: std::cell::Cell<f32>,
}

impl Default for PlaybackDisplay {
    fn default() -> Self {
        Self {
            time: rune::LiveText::new("00:00.000"),
            head: rune::Live::new([0., 0.]),
            width: Default::default(),
        }
    }
}

pub(super) fn index_clips(s: &mut State) {
    let markers = &s.snapshot.project.markers;
    let mut indices: Vec<usize> = (0..markers.len())
        .filter(|&i| !markers[i].is_point())
        .collect();
    indices.sort_by_key(|&i| markers[i].start_ms);
    s.edit.clips = indices;
}

// During steady playback, Rune can redraw video, time and playhead without
// rebuilding the element tree. Recommit on a cut, an effect, or a control change.
pub(super) fn tick_display(s: &mut State, previous: Option<(u64, bool)>) -> bool {
    let e = status(s);
    let at = e.position_ms;
    let playing = e.playing;
    s.edit.live.time.set(format_time(at));
    let page_changed = lanes::update_head(s);
    let Some((old, was_playing)) = previous else {
        return true;
    };
    if page_changed || playing != was_playing || (!playing && at != old) {
        return true;
    }
    if old == at {
        return false;
    }
    let cc = &sequence(s).subtitles;
    if cc.active(old).map(|c| &c.id) != cc.active(at).map(|c| &c.id) {
        return true;
    }
    let crosses = |edge: u64| (old < edge) != (at < edge) || (old == edge) != (at == edge);
    // The player reports changes to the visible track and mounted players.
    // Only the selected segment changes the split button or inspector.
    let Some(x) = selected(s) else { return false };
    let end = x.at_ms + x.duration_ms();
    if crosses(x.at_ms) || crosses(end) {
        return true;
    }
    if !(x.at_ms..=end).contains(&at) {
        return false;
    }
    let local = at - x.at_ms;
    let last = old.saturating_sub(x.at_ms);
    Parameter::ALL.into_iter().any(|p| {
        let keys = x.keys(p);
        let index = |ms| keys.binary_search_by_key(&ms, |k| k.offset_ms);
        index(last) != index(local)
    }) || Parameter::ALL
        .into_iter()
        .any(|p| x.value(p, last) != x.value(p, local))
}

pub(super) fn open(s: &mut State, id: &str, generation: u64, tx: &mut Tx) {
    transport_keys::release(s);
    if s.try_dispatch(
        json!({"command":"open_editor","marker_id":id,"expected_generation":generation}),
    ) {
        tx.focus(FOCUS, false);
    }
}

pub(super) fn reconcile(s: &mut State) {
    if s.dialog == Some(Dialog::Subtitle)
        && s.snapshot.editor.as_ref().map(|e| e.marker_id.as_str()) != s.edit.clip.as_deref()
    {
        captions::close(s);
    }
    let (Some(status), Some(seq)) = (&s.snapshot.editor, &s.snapshot.sequence) else {
        s.program.clear();
        s.keys = transport_keys::TransportKeys::default();
        s.edit = Workspace::default();
        s.timeline_focused_once = false;
        s.last_follow_key.clear();
        return;
    };
    let opening = s.edit.clip.as_ref() != Some(&status.marker_id);
    if opening {
        if let Some(player) = s.player.take() {
            player.pause();
        }
        s.preview = player::Preview::default();
        s.keys = transport_keys::TransportKeys::default();
        s.edit = Workspace {
            clip: Some(status.marker_id.clone()),
            ..Default::default()
        };
    }
    s.edit.captions.reconcile(seq, status.position_ms);
    s.edit.slider = None;
    s.edit.slider_target = None;
    s.edit.drag = None;
    s.edit.grab_version = None;
    if !opening && s.edit.selected.is_none() {
        return;
    }
    let next = seq
        .segments
        .iter()
        .find(|x| Some(&x.id) == s.edit.selected.as_ref())
        .or_else(|| {
            seq.segments
                .iter()
                .filter(|x| x.track == s.edit.track)
                .min_by_key(|x| x.at_ms.abs_diff(status.position_ms))
        })
        .or_else(|| if opening { seq.segments.first() } else { None });
    s.edit.selected = next.map(|x| x.id.clone());
    if let Some(segment) = next {
        s.edit.track = segment.track;
    }
}

fn sequence(s: &State) -> &Sequence {
    s.snapshot.sequence.as_ref().expect("editor sequence")
}
fn status(s: &State) -> &cliptit_core::EditorStatus {
    s.snapshot.editor.as_ref().expect("editor open")
}
fn selected(s: &State) -> Option<&Segment> {
    let id = s.edit.selected.as_ref()?;
    s.snapshot
        .sequence
        .as_ref()?
        .segments
        .iter()
        .find(|x| &x.id == id)
}
pub(super) fn command(s: &mut State, action: Op) -> bool {
    let Some(editor) = &s.snapshot.editor else {
        return false;
    };
    s.edit.notice = None;
    s.try_dispatch(json!({"command":"editor","expected_version":editor.version,"action":action}))
}
fn apply(s: &mut State, action: Edit) -> bool {
    command(s, Op::Apply { action })
}
pub(super) fn seek(s: &mut State, position_ms: u64) {
    command(
        s,
        Op::Seek {
            position_ms: position_ms.min(status(s).duration_ms),
        },
    );
}
fn toggle(s: &mut State) {
    transport_keys::toggle_play(s);
}

pub(super) fn save_selection(s: &mut State) {
    let Some(range) = status(s).selection else {
        return;
    };
    if command(
        s,
        Op::SaveMoment {
            selection_revision: Some(status(s).selection_revision),
            start_ms: range.start_ms,
            end_ms: range.end_ms,
            label: String::new(),
            color: None,
        },
    ) {
        s.edit.notice = Some("Added selection to Moments");
    }
}

pub(super) fn zoom(s: &mut State, closer: bool) {
    let duration = status(s).duration_ms;
    if duration == 0 {
        return;
    }
    let span = s.edit.span.unwrap_or(duration).min(duration);
    lanes::zoom(
        s,
        if closer {
            (span / 2).max(100).min(span)
        } else {
            span * 2
        },
    );
}
fn back(s: &mut State, tx: &mut Tx) {
    transport_keys::release(s);
    if command(s, Op::Close) {
        s.notice = "Back to source. Save the project to keep your edits.".into();
        tx.focus(transport_keys::TIMELINE_FOCUS_KEY, false);
    }
}
fn insert(s: &mut State, start_ms: u64, end_ms: u64, append: bool) {
    let track = s.edit.track;
    let at_ms = if append {
        sequence(s)
            .segments
            .iter()
            .filter(|x| x.track == track)
            .map(|x| x.at_ms + x.duration_ms())
            .max()
            .unwrap_or(0)
    } else {
        status(s).position_ms
    };
    if apply(
        s,
        Edit::Insert {
            track,
            at_ms,
            start_ms,
            end_ms,
        },
    ) {
        select_at(s, track, at_ms);
        seek(s, at_ms);
    }
}
fn select_at(s: &mut State, track: usize, at: u64) {
    s.edit.track = track;
    s.edit.selected = sequence(s)
        .segments
        .iter()
        .find(|x| x.track == track && (x.at_ms..x.at_ms + x.duration_ms()).contains(&at))
        .map(|x| x.id.clone());
}
fn split(s: &mut State) {
    let Some(segment) = selected(s) else { return };
    let track = segment.track;
    let at_ms = status(s).position_ms;
    if apply(
        s,
        Edit::Split {
            id: segment.id.clone(),
            at_ms,
        },
    ) {
        select_at(s, track, at_ms);
    }
}
fn remove(s: &mut State, ripple: bool) {
    if let Some(x) = selected(s) {
        apply(
            s,
            Edit::Delete {
                id: x.id.clone(),
                ripple,
            },
        );
    }
}
fn swap(s: &mut State, right: bool) {
    if let Some(x) = selected(s)
        && apply(
            s,
            Edit::Swap {
                id: x.id.clone(),
                right,
            },
        )
        && let Some(segment) = selected(s)
    {
        seek(s, segment.at_ms);
    }
}
fn save(s: &mut State) {
    if status(s).playing {
        command(s, Op::Pause);
    }
    s.save_current();
}
pub(super) fn on_key(s: &mut State, event: &KeyEvent, tx: &mut Tx) -> bool {
    if s.edit.captions.picker.is_some() {
        return false;
    }
    if tx.focused() == Some(captions::INLINE) {
        if event.is_command('s') {
            if captions::finish_inline(s) {
                tx.focus(FOCUS, false);
                save(s);
            }
            return true;
        }
        return false;
    }
    let repeat = tx.key_repeat();
    if event.is_command('f') || event.is_command('o') {
        if !repeat {
            back(s, tx);
            if s.snapshot.editor.is_none() {
                if event.is_command('f') {
                    tx.focus("source-search", true);
                } else {
                    s.dialog = Some(Dialog::Import);
                }
            }
        }
        return true;
    }
    if event.is_command('s') {
        if !repeat {
            save(s);
        }
        return true;
    }
    if event.is_command('z')
        || (event.mods.cmd || event.mods.ctrl || event.mods.logo)
            && matches!(&event.key,Key::Text(key) if key.eq_ignore_ascii_case("z"))
    {
        if !repeat {
            command(s, if event.mods.shift { Op::Redo } else { Op::Undo });
        }
        return true;
    }
    if event.mods.cmd || event.mods.ctrl || event.mods.logo || event.mods.alt {
        return false;
    }
    if matches!(event.key, Key::Left | Key::Right)
        && tx.focused().is_some_and(|id| id.starts_with("adjust-"))
    {
        return false;
    }

    match &event.key {
        Key::Text(key) if key.eq_ignore_ascii_case("s") => {
            if !repeat {
                if s.edit.captions.open {
                    captions::split(s)
                } else {
                    split(s)
                }
            }
        }
        Key::Delete | Key::Backspace => {
            if !repeat {
                if s.edit.captions.open {
                    captions::remove(s)
                } else {
                    remove(s, event.mods.shift)
                }
            }
        }
        Key::Escape => {
            if !repeat {
                if status(s).selection.is_some() || status(s).pending_in_ms.is_some() {
                    command(s, Op::ClearSelection);
                } else {
                    back(s, tx)
                }
            }
        }
        _ => return transport_keys::on_key(s, event, tx),
    }
    true
}

fn clip_row(s: &State, index: usize) -> El {
    let m = &s.snapshot.project.markers[s.edit.clips[index]];
    let (start, end) = (m.start_ms, m.end_ms);
    let active = m.id == status(s).marker_id;

    col()
        .w_full()
        .px(12.0)
        .py(10.0)
        .gap(7.0)
        .fill(if active {
            c(CYAN).alpha(0.05)
        } else {
            Color::TRANSPARENT
        })
        .border_sides([0.0, 0.0, 1.0, 0.0], c(LINE))
        .child(
            row()
                .w_full()
                .center_y()
                .gap(7.0)
                .child(el().w(3.0).h(14.0).fill(markers::marker_color(m)))
                .child(
                    label(markers::display_label(m), 12.0, INK)
                        .truncate()
                        .min_w(0.0)
                        .grow(1.0),
                )
                .child(mono(format_time(end - start), 10.0, AMBER)),
        )
        .child(mono(markers::time_text(start, end), 10.0, MUTED))
        .child(
            row()
                .gap(5.0)
                .child(
                    button(format!("append-{}", m.id), "+ Append", false, move |s| {
                        insert(s, start, end, true)
                    })
                    .h(24.0),
                )
                .child(
                    button(format!("place-{}", m.id), "At playhead", false, move |s| {
                        insert(s, start, end, false)
                    })
                    .h(24.0),
                ),
        )
}

fn bin(s: &State, width: f32, height: f32) -> El {
    let list = col()
        .key("edit-bin")
        .w_full()
        .min_h(0.0)
        .grow(1.0)
        .scroll(rune::ScrollSpec::default())
        .child(
            col()
                .w_full()
                .key("edit-clip-rows")
                .growth(rune::GrowthSpec::default())
                .virtual_rows(
                    s.edit.clips.len(),
                    88.,
                    |s: &State, i| {
                        format!("bin-row-{}", s.snapshot.project.markers[s.edit.clips[i]].id).into()
                    },
                    clip_row,
                )
                .virtual_rows_version(s.snapshot.project_revision)
                .virtual_overscan(1., 0.5),
        );
    col()
        .w(width)
        .h(height)
        .fill(c(PANEL))
        .border_sides([0.0, 1.0, 0.0, 0.0], c(LINE))
        .child(section(
            "SOURCE CLIPS",
            &format!("{:02}", s.edit.clips.len()),
        ))
        .child(
            row()
                .px(12.0)
                .gap(6.0)
                .center_y()
                .h(36.0)
                .child(label("Add to", 11.0, MUTED))
                .children((0..TRACKS).map(|track| {
                    button(
                        format!("target-{track}"),
                        &format!("T{}", track + 1),
                        s.edit.track == track,
                        move |s| {
                            select_at(s, track, status(s).position_ms);
                        },
                    )
                    .h(24.0)
                })),
        )
        .child(divider())
        .child(list)
}
fn latest_export(s: &State) -> Option<&cliptit_core::Job> {
    s.snapshot.jobs.iter().rev().find(|j| {
        j.operation == cliptit_core::HelperOperation::ExportTimeline
            && j.source_id == s.snapshot.project.id
    })
}
fn export_button(s: &State) -> El {
    if let Some(job) = latest_export(s)
        && job.status == cliptit_core::JobStatus::Running
    {
        let id = job.id.clone();
        return button("cancel-export", "Cancel export", false, move |s| {
            s.try_dispatch(json!({"command":"cancel_job","id":id}));
        });
    }
    action_button(
        "edit-export",
        "Export MP4",
        true,
        status(s).duration_ms > 0,
        |s| {
            s.export_path = TextEdit::new("");
            s.dialog = Some(Dialog::Export(status(s).version));
            s.error = None;
            s.edit.notice = None;
        },
    )
}
fn monitor(s: &State, width: f32, height: f32) -> El {
    let e = status(s);
    let name = s
        .snapshot
        .project
        .markers
        .iter()
        .find(|m| m.id == e.marker_id)
        .map(markers::display_label)
        .unwrap_or_default();
    col()
        .w(width)
        .h(height)
        .fill(c("#080a0d"))
        .child(
            row()
                .w_full()
                .h(34.0)
                .px(14.0)
                .gap(10.0)
                .center_y()
                .fill(c(PANEL))
                .child(el().size(5.0, 5.0).fill(c(CYAN)))
                .child(label("PROGRAM", 10.0, INK).font(TextStyle::new(10.0, 650.0).tracking(1.2)))
                .child(label(name, 12.0, MUTED).min_w(0.0).grow(1.0).truncate())
                .child(
                    button(
                        "edit-vertical",
                        if sequence(s).vertical {
                            "Shorts 9:16"
                        } else {
                            "Source ratio"
                        },
                        sequence(s).vertical,
                        |s| {
                            apply(
                                s,
                                Edit::SetVertical {
                                    vertical: !sequence(s).vertical,
                                },
                            );
                        },
                    )
                    .help("Toggle between source framing and 9:16 Shorts"),
                )
                .child(export_button(s)),
        )
        .child(captions::program(s, width, height - 84.0))
        .child(
            row()
                .w_full()
                .h(50.0)
                .px(14.0)
                .center_y()
                .gap(7.0)
                .fill(c(PANEL))
                .child(
                    mono("00:00:00.000", 16.0, CYAN)
                        .w(120.)
                        .live_text(&s.edit.live.time)
                        .key("edit-time"),
                )
                .child(mono(
                    format!("/ {}", format_time(e.duration_ms)),
                    10.0,
                    MUTED,
                ))
                .child(el().grow(1.0))
                .child(mono(format!("{}x", e.rate), 11., MUTED).key("edit-rate"))
                .child(button("edit-start", "|<", false, |s| seek(s, 0)).label("Go to start"))
                .child(action_button(
                    "edit-play",
                    if e.playing { "Pause" } else { "Play" },
                    true,
                    e.duration_ms > 0,
                    toggle,
                ))
                .child(
                    button("edit-end", ">|", false, |s| seek(s, status(s).duration_ms))
                        .label("Go to end"),
                ),
        )
}
pub(super) fn view(s: &State, width: f32, height: f32) -> El {
    let main_h = height - 52.0 - lanes::height(s) - 26.0;
    let left = (width * 0.17).clamp(234.0, 300.0);
    let right = (width * 0.20).clamp(288.0, 342.0);
    let e = status(s);
    let error = s.error.as_ref().or(s.snapshot.recovery.error.as_ref());
    let export = latest_export(s).map(|j| match j.status {
        cliptit_core::JobStatus::Succeeded => {
            format!("Exported {}", j.artifact_path.as_deref().unwrap_or("MP4"))
        }
        cliptit_core::JobStatus::Running | cliptit_core::JobStatus::Queued => {
            "Exporting MP4...".to_string()
        }
        _ => j
            .error
            .as_ref()
            .map_or("Export cancelled".to_string(), |e| e.to_string()),
    });
    let selection_hint = if let Some(range) = e.selection {
        Some(format!(
            "In {}   Out {}   Enter adds a Moment. Esc clears.",
            format_time(range.start_ms),
            format_time(range.end_ms)
        ))
    } else {
        e.pending_in_ms
            .map(|at| format!("In {}   O sets Out. Esc clears.", format_time(at)))
    };
    let hint = error
        .map(String::as_str)
        .or(selection_hint.as_deref())
        .or(s.edit.notice)
        .or(export.as_deref())
        .unwrap_or(if s.edit.captions.open {
            "Click a word to cut before it. Drag a divider to move the split or click it to merge."
        } else {
            "Drag a segment to move it. The top track supplies video. All active tracks mix audio."
        });
    let shortcuts = "SPACE/K play   J/L shuttle   Arrows frame   M mark   I/O range   S split   +/- zoom   ESC back";
    col()
        .key(FOCUS)
        // Rune consumes Space on a focusable region before window shortcuts.
        .on_key(|s: &mut State, event, tx| {
            s.edit.captions.picker.is_none()
                && tx.focused() != Some(captions::INLINE)
                && matches!(&event.key,Key::Text(key) if key==" ")
                && transport_keys::on_key(s, event, tx)
        })
        .on_key_up(transport_keys::on_key_up)
        .on_window_focus(|s: &mut State, focused, _| {
            if !focused {
                transport_keys::release(s)
            }
        })
        .on_focus_within_change(|s: &mut State, within, _| {
            if !within && s.snapshot.editor.is_some() {
                transport_keys::release(s)
            }
        })
        .focusable(true)
        .w_full()
        .h_full()
        .fill(c(BG))
        .child(
            row()
                .w_full()
                .h(52.0)
                .pl(86.0)
                .pr(14.0)
                .gap(9.0)
                .center_y()
                .fill(c("#14181d"))
                .border_sides([0.0, 0.0, 1.0, 0.0], c(LINE))
                .child(button_tx("edit-back", "<  Source", false, back))
                .child(button("edit-video", "Video", !s.edit.captions.open, |s| {
                    s.edit.captions.open = false
                }))
                .child(button(
                    "edit-subtitles",
                    "Subtitles",
                    s.edit.captions.open,
                    captions::show,
                ))
                .child(
                    label("CLIP EDITOR", 12.0, CYAN)
                        .font(TextStyle::new(12.0, 650.0).tracking(1.4)),
                )
                .child(
                    label(s.snapshot.project.title.clone(), 12.0, INK)
                        .truncate()
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(mono(
                    if s.snapshot.project.is_demo {
                        "SYNTHETIC DEMO"
                    } else {
                        ""
                    },
                    10.0,
                    AMBER,
                ))
                .child(mono(
                    if s.snapshot.dirty { "UNSAVED" } else { "SAVED" },
                    10.0,
                    if s.snapshot.dirty { AMBER } else { MUTED },
                ))
                .child(action_button("edit-undo", "Undo", false, e.can_undo, |s| {
                    command(s, Op::Undo);
                }))
                .child(action_button("edit-redo", "Redo", false, e.can_redo, |s| {
                    command(s, Op::Redo);
                }))
                .child(button("edit-save", "Save project", true, save)),
        )
        .child(
            row()
                .w_full()
                .h(main_h)
                .child(if s.edit.captions.open {
                    captions::list(s, left, main_h)
                } else {
                    rune::memo(
                        "edit-bin-panel",
                        (
                            s.snapshot.project_revision,
                            &e.marker_id,
                            s.edit.track,
                            left.to_bits(),
                            main_h.to_bits(),
                        ),
                        || bin(s, left, main_h),
                    )
                })
                .child(monitor(s, width - left - right, main_h))
                .child(if s.edit.captions.open {
                    captions::inspector(s, right, main_h)
                } else {
                    inspector::view(s, right, main_h)
                }),
        )
        .child(lanes::view(s, width))
        .child(
            row()
                .w_full()
                .h(26.0)
                .px(14.0)
                .center_y()
                .gap(10.0)
                .fill(c(PANEL))
                .child(
                    label(hint, 11.0, if error.is_some() { "#ff9991" } else { MUTED })
                        .key("edit-status")
                        .truncate()
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(mono(shortcuts, 10.0, MUTED)),
        )
        .children(captions::dropdown(s))
}
