//! Sequence workspace. The UI owns the selection, viewport and pending drags.
//! The engine owns playback, edit history and the persisted sequence.
use super::*;
use cliptit_core::{EditAction as Edit, EditorCommand as Op, Parameter, Segment, Sequence, TRACKS};
use rune::{Drag, Phase, Shape};

mod inspector;
mod lanes;

const FOCUS: &str = "edit-workspace";
const LANE_COLORS: [&str; TRACKS] = [CYAN, "#a6acff", AMBER];

#[derive(Default)]
pub(super) struct Workspace {
    clip: Option<String>,
    selected: Option<String>,
    track: usize,
    // None fits the sequence. Otherwise the viewport follows the playhead.
    span: Option<u64>,
    start: u64,
    drag: Option<lanes::DropTarget>,
    grab_version: Option<u64>,
    slider: Option<(String, f32)>,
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
    let (Some(status), Some(seq)) = (&s.snapshot.editor, &s.snapshot.sequence) else {
        s.program.clear();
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
    s.edit.slider = None;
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
fn command(s: &mut State, action: Op) -> bool {
    let Some(editor) = &s.snapshot.editor else {
        return false;
    };
    s.try_dispatch(json!({"command":"editor","expected_version":editor.version,"action":action}))
}
fn apply(s: &mut State, action: Edit) -> bool {
    command(s, Op::Apply { action })
}
fn seek(s: &mut State, position_ms: u64) {
    command(
        s,
        Op::Seek {
            position_ms: position_ms.min(status(s).duration_ms),
        },
    );
}
fn toggle(s: &mut State) {
    command(
        s,
        if status(s).playing {
            Op::Pause
        } else {
            Op::Play
        },
    );
}
fn back(s: &mut State, tx: &mut Tx) {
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
    let repeat = tx.key_repeat();
    if event.is_command('s') {
        if !repeat {
            save(s);
        }
        return true;
    }
    if (event.mods.cmd || event.mods.ctrl || event.mods.logo)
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
    let at = status(s).position_ms;
    let step = if event.mods.shift { 1_000 } else { 10 };
    match &event.key {
        Key::Left => seek(s, at.saturating_sub(step)),
        Key::Right => seek(s, at.saturating_add(step)),
        Key::Home => seek(s, 0),
        Key::End => seek(s, status(s).duration_ms),
        Key::Text(key) if key == " " => {
            if !repeat {
                toggle(s)
            }
        }
        Key::Text(key) if key.eq_ignore_ascii_case("s") => {
            if !repeat {
                split(s)
            }
        }
        Key::Delete | Key::Backspace => {
            if !repeat {
                remove(s, event.mods.shift)
            }
        }
        Key::Escape => {
            if !repeat {
                back(s, tx)
            }
        }
        _ => return false,
    }
    true
}

fn bin(s: &State, width: f32, height: f32) -> El {
    let mut clips: Vec<_> = s
        .snapshot
        .project
        .markers
        .iter()
        .filter(|m| !m.is_point())
        .collect();
    clips.sort_by_key(|m| m.start_ms);
    let mut list = col()
        .w_full()
        .min_h(0.0)
        .grow(1.0)
        .key("edit-bin")
        .scroll(rune::ScrollSpec::default());
    for m in &clips {
        let (start, end) = (m.start_ms, m.end_ms);
        let active = m.id == status(s).marker_id;
        list = list.child(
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
                ),
        );
    }
    col()
        .w(width)
        .h(height)
        .fill(c(PANEL))
        .border_sides([0.0, 1.0, 0.0, 0.0], c(LINE))
        .child(section("SOURCE CLIPS", &format!("{:02}", clips.len())))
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
                .child(mono("SEQUENCE TIME", 9.0, MUTED)),
        )
        .child(s.program.view(width, height - 84.0))
        .child(
            row()
                .w_full()
                .h(50.0)
                .px(14.0)
                .center_y()
                .gap(7.0)
                .fill(c(PANEL))
                .child(mono(format_time(e.position_ms), 16.0, CYAN).key("edit-time"))
                .child(mono(
                    format!("/ {}", format_time(e.duration_ms)),
                    10.0,
                    MUTED,
                ))
                .child(el().grow(1.0))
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
    let main_h = height - 52.0 - lanes::HEIGHT - 26.0;
    let left = (width * 0.17).clamp(234.0, 300.0);
    let right = (width * 0.20).clamp(288.0, 342.0);
    let e = status(s);
    let error = s.error.as_ref().or(s.snapshot.recovery.error.as_ref());
    let hint = error.map(String::as_str).unwrap_or(
        "Drag a segment to move it. The top track supplies video. All active tracks mix audio.",
    );
    let shortcuts =
        "SPACE play   S split   DEL lift   SHIFT+DEL ripple   Arrows 10 ms   ESC source";
    col()
        .key(FOCUS)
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
                .child(bin(s, left, main_h))
                .child(monitor(s, width - left - right, main_h))
                .child(inspector::view(s, right, main_h)),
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
}
