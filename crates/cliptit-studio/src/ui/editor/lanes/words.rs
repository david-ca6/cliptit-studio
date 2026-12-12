//! Word positions use the same viewport as the CC blocks. A divider edits
//! only its two neighbors. Keep the drag local until pointer release.
use super::*;
use cliptit_core::{SubtitleAction, SubtitleCue};

pub(super) const HEIGHT: f32 = 28.;

#[derive(Clone, Copy, Hash)]
pub(in crate::ui::editor) struct BoundaryDrag {
    left: usize,
    version: u64,
    moved: bool,
    original_count: usize,
    count: usize,
    at: u64,
}

fn nearest(left: &SubtitleCue, right: &SubtitleCue, target: u64) -> (usize, u64) {
    let n = left.words.len();
    std::iter::once((n, right.start_ms))
        .chain(left.split_points())
        .chain(right.split_points().map(|(i, at)| (n + i, at)))
        .min_by_key(|&(_, at)| target.abs_diff(at))
        .unwrap()
}

fn divider(w: Window, i: usize, right: &SubtitleCue, version: u64) -> El {
    let x = w.x(right.start_ms);
    el().key(format!("cc-divider-{}", right.id))
        .absolute((x - 6.).clamp(0., (w.width - 12.).max(0.)), 0.)
        .size(12., HEIGHT)
        .center()
        .role("button")
        .label("Merge subtitles")
        .help("Click to merge. Drag to move the split between words.")
        .hover(c(CYAN).alpha(0.24))
        .child(el().w(4.).h(HEIGHT - 4.).radius(2.).fill(c(CYAN)))
        .on_drag(move |s: &mut State, d: &mut Drag, tx| {
            if d.cancelled() || s.snapshot.editor.is_none() {
                s.edit.captions.boundary = None;
                return;
            }
            // Only the input blur may advance the rendered version. Any
            // other edit invalidates the rendered pair of neighbors.
            let stale =
                status(s).version != version && s.edit.captions.inline_from != Some(version);
            if d.phase == Phase::Down && (stale || !captions::finish_inline(s)) {
                return;
            }
            let current = status(s).version;
            let cues = &s.snapshot.sequence.as_ref().unwrap().subtitles.cues;
            let Some([left, right]) = cues.get(i..i + 2) else {
                return;
            };
            let left = left.timed();
            let right = right.timed();
            let n = left.words.len();
            if d.phase == Phase::Down {
                tx.focus(FOCUS, false);
                s.edit.captions.boundary = Some(BoundaryDrag {
                    left: i,
                    version: current,
                    original_count: n,
                    moved: false,
                    count: n,
                    at: right.start_ms,
                });
                if status(s).playing {
                    command(s, Op::Pause);
                }
            } else if let Some(mut drag) = s
                .edit
                .captions
                .boundary
                .filter(|b| b.left == i && b.version == current)
            {
                drag.moved |= d.dx.abs() > 3. || d.dy.abs() > 3.;
                (drag.count, drag.at) = nearest(&left, &right, w.at(x + d.dx));
                if d.phase == Phase::Up {
                    s.edit.captions.boundary = None;
                    let id = left.id.clone();
                    let (action, index) = if !drag.moved {
                        (SubtitleAction::Merge { id, next: true }, i)
                    } else if drag.count != n {
                        (
                            SubtitleAction::MoveBoundary {
                                id,
                                next_id: right.id.clone(),
                                after_word: drag.count,
                            },
                            i + 1,
                        )
                    } else {
                        return;
                    };
                    if captions::edit(s, action) {
                        captions::select(s, index);
                    }
                } else {
                    s.edit.captions.boundary = Some(drag);
                }
            }
            tx.instant();
        })
}

pub(super) fn view(s: &State, w: Window) -> El {
    let cues = &s.snapshot.sequence.as_ref().unwrap().subtitles.cues;
    let version = status(s).version;
    let panel = &s.edit.captions;
    let mut strip = el().w(w.width).h(HEIGHT).clip_soft(0.).key("cc-words");
    let mut handles = Vec::new();
    let first = cues.partition_point(|cue| cue.end_ms <= w.start);
    let mut last_handle = -12.;
    for (i, cue) in cues
        .iter()
        .enumerate()
        .skip(first)
        .take_while(|(_, cue)| cue.start_ms < w.start + w.span)
    {
        let x = w.x(cue.start_ms);
        if i > 0 && x >= 0. && x >= last_handle + 12. {
            handles.push(divider(w, i - 1, cue, version));
            last_handle = x;
        }
        let cue = cue.timed();
        let mut points = cue.split_points().peekable();
        for (j, word) in cue.words.iter().enumerate() {
            let cut = points.next_if(|&(n, _)| n == j).is_some();
            let start = w.x(word.start_ms).max(0.);
            let end = w
                .x(cue
                    .words
                    .get(j + 1)
                    .map_or(cue.end_ms, |next| next.start_ms))
                .min(w.width);
            let width = end - start;
            if width < 3. {
                continue;
            }
            let selected =
                if let Some(b) = panel.boundary.filter(|b| b.left == i || b.left + 1 == i) {
                    let index = if i == b.left { j } else { b.original_count + j };
                    index < b.count
                } else {
                    panel.selected == Some(i)
                };
            let mut cell = el()
                .key(format!("cc-token-{}-{j}", cue.id))
                .absolute(start, 2.)
                .size(width - 1., HEIGHT - 4.)
                .clip_soft(2.)
                .center_y()
                .fill(c(if selected { "#3c3323" } else { SURFACE }));
            if width > 12. {
                let pad = if i > 0 && j == 0 { 7. } else { 3. };
                cell = cell.child(
                    label(&word.text, 11., if selected { AMBER } else { INK })
                        .pl(pad)
                        .w(width - 2.)
                        .truncate(),
                );
            }
            cell = if cut {
                cell.role("button")
                    .label(format!("Split before {}", word.text))
                    .help(format!("Split before \"{}\"", word.text))
                    .hover(c(CYAN).alpha(0.22))
                    .on_press(move |s: &mut State, tx: &mut Tx| {
                        if status(s).version != version {
                            return;
                        }
                        let id = sequence(s).subtitles.cues[i].id.clone();
                        if captions::edit(s, SubtitleAction::Split { id, after_word: j }) {
                            captions::select(s, i + 1);
                            tx.focus(FOCUS, false);
                        }
                    })
            } else {
                cell.help(&word.text)
            };
            strip = strip.child(cell);
        }
    }
    strip = strip.children(handles);
    if let Some(b) = panel.boundary {
        strip = strip.child(
            el().absolute(w.x(b.at) - 1., 0.)
                .size(3., HEIGHT)
                .fill(c(AMBER)),
        );
    }
    let detail = (w.width * 4.).round() as u64;
    let zoomed = w.span <= detail && w.span < status(s).duration_ms;
    row()
        .w_full()
        .h(HEIGHT)
        .fill(c(BG))
        .child(
            row().w(GUTTER).h(HEIGHT).pl(9.).center_y().child(
                button(
                    "cc-word-zoom",
                    if zoomed { "Fit clip" } else { "Zoom to words" },
                    zoomed,
                    move |s| {
                        zoom(
                            s,
                            if zoomed {
                                u64::MAX
                            } else {
                                detail.min(w.span / 2).max(100)
                            },
                        )
                    },
                )
                .h(24.)
                .help("Zoom around the playhead to see individual words"),
            ),
        )
        .child(strip)
}
