use super::*;
use crate::ui::timeline::perf::{
    project_waveform_columns, select_waveform_peaks, visible_waveform_slice,
};

mod words;
pub(super) use words::BoundaryDrag;

fn show_words(s: &State) -> bool {
    s.edit.captions.open && !sequence(s).subtitles.cues.is_empty()
}
pub(super) fn height(s: &State) -> f32 {
    HEIGHT + if show_words(s) { words::HEIGHT } else { 0. }
}

const GUTTER: f32 = 142.0;
const LANE: f32 = 64.0;
const RULER: f32 = 26.0;
const TOOLS: f32 = 44.0;
const CC: f32 = 38.;
pub(super) const HEIGHT: f32 = CC + TOOLS + RULER + LANE * TRACKS as f32;

#[derive(Hash)]
pub(super) struct DropTarget {
    id: String,
    track: usize,
    at: u64,
}

#[derive(Clone, Copy)]
struct Window {
    start: u64,
    span: u64,
    width: f32,
}
impl Window {
    fn new(s: &State, width: f32) -> Self {
        let e = status(s);
        let duration = e.duration_ms.max(1);
        let span = s.edit.span.unwrap_or(duration).min(duration);
        let mut start = s.edit.start.min(duration - span);
        if e.position_ms < start || e.position_ms > start + span {
            start = e.position_ms.saturating_sub(span / 2).min(duration - span);
        }
        Self { start, span, width }
    }
    fn x(self, at: u64) -> f32 {
        ((at as f64 - self.start as f64) / self.span as f64 * self.width as f64) as f32
    }
    fn at(self, x: f32) -> u64 {
        self.start + ((x / self.width).clamp(0.0, 1.0) as f64 * self.span as f64).round() as u64
    }
}

pub(super) fn zoom(s: &mut State, span: u64) {
    let e = status(s);
    let length = span.min(e.duration_ms.max(1));
    s.edit.start = e
        .position_ms
        .saturating_sub(length / 2)
        .min(e.duration_ms.saturating_sub(length));
    s.edit.span = if span >= status(s).duration_ms {
        None
    } else {
        Some(length)
    };
}
fn tools(s: &State, w: Window) -> El {
    let target = selected(s);
    let at = status(s).position_ms;
    let can_split = target.is_some_and(|x| x.at_ms < at && at < x.at_ms + x.duration_ms());
    let neighbor = |right: bool| {
        target.is_some_and(|x| {
            sequence(s)
                .segments
                .iter()
                .any(|y| y.track == x.track && y.id != x.id && (y.at_ms > x.at_ms) == right)
        })
    };
    let bar = row()
        .h(TOOLS)
        .w_full()
        .center_y()
        .px(12.0)
        .gap(6.0)
        .fill(c(PANEL))
        .border_sides([1.0, 0.0, 1.0, 0.0], c(LINE))
        .child(
            label("SEQUENCE", 10.0, INK)
                .font(TextStyle::new(10.0, 650.0).tracking(1.4))
                .w(GUTTER - 18.0),
        );
    let bar = if s.edit.captions.open {
        bar.child(captions::tools(s))
    } else {
        bar.child(action_button("split", "Split  S", true, can_split, split))
            .child(
                action_button("lift", "Delete", false, target.is_some(), |s| {
                    remove(s, false)
                })
                .help("Leave a gap"),
            )
            .child(
                action_button(
                    "ripple",
                    "Ripple this track",
                    false,
                    target.is_some(),
                    |s| remove(s, true),
                )
                .help("Close the gap on this track"),
            )
            .child(el().w(1.0).h(18.0).fill(c(LINE)))
            .child(action_button(
                "swap-left",
                "< Earlier",
                false,
                neighbor(false),
                |s| swap(s, false),
            ))
            .child(action_button(
                "swap-right",
                "Later >",
                false,
                neighbor(true),
                |s| swap(s, true),
            ))
    };
    bar.child(el().grow(1.0))
        .child(mono(
            format!("{} visible", format_time(w.span)),
            10.0,
            MUTED,
        ))
        .child(action_button(
            "edit-zoom-out",
            "-",
            false,
            w.span < status(s).duration_ms,
            move |s| zoom(s, w.span * 2),
        ))
        .child(action_button(
            "edit-zoom-in",
            "+",
            false,
            w.span > 100,
            move |s| zoom(s, (w.span / 2).max(100)),
        ))
        .child(button("edit-fit", "Fit", false, |s| zoom(s, u64::MAX)))
}

fn waveform(s: &State, x: &Segment, from: u64, to: u64, width: f32) -> Shape {
    let project = &s.snapshot.project;
    let color = c(LANE_COLORS[x.track]);
    let start = x.start_ms + (from - x.at_ms);
    let end = x.start_ms + (to - x.at_ms);
    let peaks = select_waveform_peaks(project, end - start, width);
    let mut shape = Shape::new().rect([0.0, 22.0, width, 1.0], color.alpha(0.25));
    if !peaks.is_empty() {
        let slice = visible_waveform_slice(peaks, start, end);
        let columns = project_waveform_columns(slice, start, end, width);
        for (i, (low, high)) in columns.into_iter().enumerate() {
            if high - low > 0.0001 {
                let offset = from - x.at_ms + ((i as f32 / width) * (end - start) as f32) as u64;
                let level = sequence(s).levels[x.track] * x.value(Parameter::Volume, offset) * 13.0;
                if level > 0.0 {
                    shape = shape.rect(
                        [
                            i as f32,
                            39.0 - high * level,
                            1.0,
                            ((high - low) * level).max(1.0),
                        ],
                        color.alpha(0.72),
                    );
                }
            }
        }
    }
    for marker in project
        .markers
        .iter()
        .filter(|m| m.is_point() && (start..end).contains(&m.start_ms))
    {
        let px = (marker.start_ms - start) as f32 / (end - start) as f32 * width;
        let accent = markers::marker_color(marker);
        shape = shape
            .rect([px, 0., 1., 55.], accent)
            .rect([px, 0., 5., 5.], accent);
    }
    for (keys, y, accent) in [
        (&x.zoom_keys, 18.0, AMBER),
        (&x.center_x_keys, 25., AMBER),
        (&x.center_y_keys, 32., AMBER),
        (&x.volume_keys, 51.0, CYAN),
    ] {
        for key in keys {
            let point = x.at_ms + key.offset_ms;
            if (from..=to).contains(&point) {
                let px = (point - from) as f32 / (to - from) as f32 * width;
                shape = shape.rect(
                    [(px - 2.0).clamp(0.0, (width - 5.0).max(0.0)), y, 4.0, 4.0],
                    c(accent),
                );
            }
        }
    }
    shape
}

fn drop_target(s: &State, w: Window, x: &Segment, d: &Drag) -> DropTarget {
    let track =
        (x.track as i32 - (d.dy / LANE).round() as i32).clamp(0, TRACKS as i32 - 1) as usize;
    let mut at = x
        .at_ms
        .saturating_add_signed((d.dx as f64 / w.width as f64 * w.span as f64).round() as i64);
    let mut tolerance = (7.0 / w.width * w.span as f32).round() as u64;
    let initial = at;
    for other in sequence(s)
        .segments
        .iter()
        .filter(|o| o.id != x.id && o.track == track)
    {
        for edge in [
            Some(other.at_ms + other.duration_ms()),
            other.at_ms.checked_sub(x.duration_ms()),
        ]
        .into_iter()
        .flatten()
        {
            if initial.abs_diff(edge) <= tolerance {
                tolerance = initial.abs_diff(edge);
                at = edge;
            }
        }
    }
    DropTarget {
        id: x.id.clone(),
        track,
        at,
    }
}

fn block(s: &State, w: Window, x: &Segment, from: u64, to: u64) -> El {
    let left = w.x(from);
    let width = (w.x(to) - left - 1.0).max(2.0);
    let focused = s.edit.selected.as_ref() == Some(&x.id);
    let color = c(LANE_COLORS[x.track]);
    let id = x.id.clone();
    let track = x.track;
    let mut block = el()
        .key(format!("segment-{id}"))
        .absolute(left, 3.0)
        .w(width)
        .h(LANE - 6.0)
        .frame_motion(rune::Anim::INSTANT)
        .radius(4.0)
        .clip_soft(0.0)
        .fill(color.alpha(if focused { 0.23 } else { 0.12 }))
        .border(
            if focused { 1.5 } else { 1.0 },
            color.alpha(if focused { 1.0 } else { 0.48 }),
        )
        .shape(waveform(s, x, from, to, width))
        .role("button")
        .label(format!(
            "Track {} segment from {}",
            track + 1,
            format_time(x.start_ms)
        ))
        .help(format!(
            "Source {}. Drag to move.",
            markers::time_text(x.start_ms, x.end_ms)
        ))
        .on_drag(move |s: &mut State, d: &mut Drag, tx| {
            if d.cancelled() {
                s.edit.drag = None;
                s.edit.grab_version = None;
                return;
            }
            if d.phase == Phase::Down {
                tx.focus(FOCUS, false);
                s.edit.captions.open = false;
                s.edit.track = track;
                s.edit.selected = Some(id.clone());
                s.edit.grab_version = Some(status(s).version);
                s.edit.start = w.start;
                if !status(s).playing {
                    seek(s, w.at(left + d.x));
                }
            } else if let Some(seg) = selected(s).filter(|x| x.id == id) {
                let moving = d.dx.abs() > 3.0 || d.dy.abs() > 3.0;
                let target = moving.then(|| drop_target(s, w, seg, d));
                if d.phase == Phase::Up {
                    let original = (seg.track, seg.at_ms);
                    s.edit.drag = None;
                    let version = s.edit.grab_version.take();
                    if let Some(target) = target
                        && (target.track, target.at) != original
                        && version == Some(status(s).version)
                        && apply(
                            s,
                            Edit::Move {
                                id: id.clone(),
                                track: target.track,
                                at_ms: target.at,
                            },
                        )
                    {
                        seek(s, target.at);
                    }
                } else {
                    s.edit.drag = target;
                }
            }
            tx.instant();
        });
    if width > 50.0 {
        block = block.child(
            mono(
                format!(
                    "IN {}    LEN {}",
                    format_time(x.start_ms),
                    format_time(x.duration_ms())
                ),
                10.0,
                LANE_COLORS[track],
            )
            .absolute(7.0, 4.0)
            .w(width - 12.0)
            .truncate(),
        );
    }
    block
}

fn lane(s: &State, w: Window, track: usize) -> El {
    let level = sequence(s).levels[track];
    let current = s.edit.track == track;
    let mut body = el()
        .w(w.width)
        .h(LANE)
        .clip_soft(0.0)
        .fill(c(if current { "#191f24" } else { "#13171c" }))
        .key(format!("lane-{track}"))
        .on_drag(move |s: &mut State, d: &mut Drag, tx| {
            if !d.cancelled() {
                let at = w.at(d.x);
                tx.focus(FOCUS, false);
                select_at(s, track, at);
                seek(s, at);
                tx.instant();
            }
        });
    for x in sequence(s).segments.iter().filter(|x| x.track == track) {
        let from = x.at_ms.max(w.start);
        let to = (x.at_ms + x.duration_ms()).min(w.start + w.span);
        if from < to {
            body = body.child(block(s, w, x, from, to));
        }
    }
    if let Some(target) = &s.edit.drag
        && target.track == track
        && let Some(x) = selected(s).filter(|x| x.id == target.id)
    {
        body = body.child(
            el().absolute(w.x(target.at), 3.0)
                .w((w.x(target.at + x.duration_ms()) - w.x(target.at)).max(2.0))
                .h(LANE - 6.0)
                .radius(4.0)
                .fill(c(AMBER).alpha(0.23))
                .border(1.0, c(AMBER))
                .child(mono(format_time(target.at), 10.0, AMBER).absolute(6.0, 5.0)),
        );
    }
    row()
        .h(LANE)
        .w_full()
        .border_sides([0.0, 0.0, 1.0, 0.0], c(LINE))
        .child(
            row()
                .w(GUTTER)
                .h(LANE)
                .px(12.0)
                .center_y()
                .gap(10.0)
                .fill(c(if current { "#20272d" } else { PANEL }))
                .child(el().w(3.0).h(32.0).radius(1.5).fill(c(LANE_COLORS[track])))
                .child(
                    col()
                        .gap(4.0)
                        .child(label(format!("Track {}", track + 1), 12.0, INK))
                        .child(mono(format!("A/V   {:.0}%", level * 100.0), 10.0, MUTED)),
                )
                .on_press(move |s: &mut State, _: &mut Tx| {
                    select_at(s, track, status(s).position_ms)
                }),
        )
        .child(body)
}

pub(super) fn update_head(s: &mut State) -> bool {
    let w = Window::new(s, s.edit.live.width.get());
    let changed = s.edit.start != w.start;
    s.edit.start = w.start;
    let x = w.x(status(s).position_ms).min((w.width - 1.).max(0.));
    s.edit.live.head.set([x, 0.]);
    changed
}

#[derive(Hash, Clone, Copy)]
pub(super) struct CueDrag {
    index: usize,
    edge: i8,
    start: u64,
    end: u64,
    version: u64,
}

fn cc_lane(s: &State, w: Window) -> El {
    let panel = &s.edit.captions;
    let cues = &sequence(s).subtitles.cues;
    let mut strip = el().w(w.width).h(CC).clip_soft(0.).key("cc-lane");
    if cues.is_empty() {
        strip = strip.child(
            label(
                "Generate subtitles from the transcript or add one at the playhead.",
                11.,
                MUTED,
            )
            .absolute(9., 11.),
        );
    }
    let first = cues.partition_point(|cue| cue.end_ms <= w.start);
    for (i, cue) in cues
        .iter()
        .enumerate()
        .skip(first)
        .take_while(|(_, cue)| cue.start_ms < w.start + w.span)
    {
        let x = w.x(cue.start_ms).max(0.);
        let width = (w.x(cue.end_ms).min(w.width) - x - 1.).max(2.);
        let selected = panel.open && panel.selected == Some(i);
        let version = status(s).version;
        let left = cue.start_ms >= w.start;
        let right = cue.end_ms <= w.start + w.span;
        let mut block = el()
            .key(format!("cc-block-{}", cue.id))
            .absolute(x, 3.)
            .size(width, CC - 6.)
            .clip_soft(0.)
            .radius(4.)
            .frame_motion(rune::Anim::INSTANT)
            .fill(c(AMBER).alpha(if selected { 0.29 } else { 0.12 }))
            .border(1., c(AMBER).alpha(if selected { 1. } else { 0.45 }))
            .role("button")
            .label(&cue.text)
            .help(format!(
                "{}   {}",
                markers::time_text(cue.start_ms, cue.end_ms),
                cue.text
            ))
            .on_drag(move |s: &mut State, d: &mut Drag, tx| {
                if d.cancelled() || status(s).version != version {
                    s.edit.captions.drag = None;
                    return;
                }
                let cues = &sequence(s).subtitles.cues;
                let Some(cue) = cues.get(i) else { return };
                let start = cue.start_ms;
                let end = cue.end_ms;
                if d.phase == Phase::Down {
                    tx.focus(FOCUS, false);
                    let handle = (width * 0.25).min(8.);
                    let edge = if left && d.x < handle {
                        -1
                    } else if right && d.x > width - handle {
                        1
                    } else {
                        0
                    };
                    s.edit.captions.open = true;
                    captions::choose(s, Some(i));
                    s.edit.captions.drag = Some(CueDrag {
                        index: i,
                        edge,
                        start,
                        end,
                        version,
                    });
                    s.edit.start = w.start;
                } else if let Some(mut drag) = s
                    .edit
                    .captions
                    .drag
                    .filter(|d| d.index == i && d.version == version)
                {
                    let min = i.checked_sub(1).map_or(0, |prev| cues[prev].end_ms);
                    let max = cues
                        .get(i + 1)
                        .map_or(status(s).duration_ms, |c| c.start_ms);
                    let delta = (d.dx as f64 / w.width as f64 * w.span as f64).round() as i64;
                    if d.dx.abs() <= 2. {
                        drag.start = start;
                        drag.end = end;
                    } else {
                        match drag.edge {
                            -1 => {
                                drag.start = start.saturating_add_signed(delta).clamp(min, end - 1)
                            }
                            1 => drag.end = end.saturating_add_signed(delta).clamp(start + 1, max),
                            _ => {
                                drag.start = start
                                    .saturating_add_signed(delta)
                                    .clamp(min, max - (end - start));
                                drag.end = drag.start + (end - start);
                            }
                        }
                    }
                    if d.phase == Phase::Up {
                        s.edit.captions.drag = None;
                        if (drag.start, drag.end) != (start, end) {
                            captions::retime(s, drag.start, drag.end);
                        } else {
                            seek(s, w.at(x + d.x).clamp(start, end - 1));
                        }
                    } else {
                        s.edit.captions.drag = Some(drag);
                    }
                }
                tx.instant();
            });
        if width > 20. {
            block = block.child(
                label(&cue.text, 11., if selected { INK } else { AMBER })
                    .absolute(8., 7.)
                    .w(width - 16.)
                    .truncate(),
            );
            if selected {
                for offset in [3., width - 5.] {
                    block =
                        block.child(el().absolute(offset, 8.).size(2., CC - 22.).fill(c(AMBER)));
                }
            }
        }
        strip = strip.child(block);
    }
    if let Some(d) = panel.drag {
        strip = strip.child(
            el().absolute(w.x(d.start), 2.)
                .size((w.x(d.end) - w.x(d.start)).max(1.), CC - 4.)
                .border(1., c(AMBER))
                .fill(c(AMBER).alpha(0.14)),
        );
    }
    row()
        .w_full()
        .h(CC)
        .fill(c("#15171a"))
        .border_sides([0., 0., 1., 0.], c(LINE))
        .child(
            row()
                .w(GUTTER)
                .h(CC)
                .pl(9.)
                .center_y()
                .child(button("cc-open", "CC   Subtitles", panel.open, captions::show).h(25.)),
        )
        .child(strip)
}

pub(super) fn view(s: &State, width: f32) -> El {
    let w = Window::new(s, width - GUTTER);
    let mut ruler = el()
        .key("sequence-ruler")
        .w(w.width)
        .h(RULER)
        .clip_soft(0.0)
        .on_drag(move |s: &mut State, d: &mut Drag, tx| {
            if !d.cancelled() {
                tx.focus(FOCUS, false);
                s.edit.start = w.start;
                seek(s, w.at(d.x));
                tx.instant();
            }
        });
    let e = status(s);
    if let Some(range) = e.selection {
        let x = w.x(range.start_ms).max(0.);
        let end = w.x(range.end_ms).min(w.width);
        if end > x {
            ruler = ruler.child(
                el().absolute(x, 0.)
                    .size(end - x, RULER)
                    .fill(c(AMBER).alpha(0.22))
                    .border_sides([0., 1., 2., 1.], c(AMBER)),
            );
        }
    } else if let Some(at) = e.pending_in_ms {
        ruler = ruler.child(el().absolute(w.x(at), 0.).size(2., RULER).fill(c(AMBER)));
    }
    let ticks = (w.width / 110.0).floor().max(1.0) as usize;
    for i in 0..ticks {
        let x = i as f32 / ticks as f32 * w.width;
        ruler = ruler
            .child(el().absolute(x, 16.0).size(1.0, 10.0).fill(c(LINE)))
            .child(mono(format_time(w.at(x)), 10.0, MUTED).absolute(x + 6.0, 5.0));
    }
    s.edit.live.width.set(w.width);
    s.edit
        .live
        .head
        .set([w.x(status(s).position_ms).min(w.width - 1.), 0.]);
    col()
        .w_full()
        .h(height(s))
        .fill(c(BG))
        .child(tools(s, w))
        .child(
            row()
                .h(RULER)
                .child(mono("LINKED A/V", 9.0, MUTED).w(GUTTER).pl(12.0).pt(6.0))
                .child(ruler),
        )
        .child(rune::memo(
            "cc-words-row",
            (
                e.version,
                s.edit.captions.open,
                s.edit.captions.selected,
                s.edit.captions.boundary,
                w.start,
                w.span,
                w.width.to_bits(),
            ),
            || {
                if show_words(s) {
                    words::view(s, w)
                } else {
                    el().h(0.)
                }
            },
        ))
        .child(rune::memo(
            "cc-timeline",
            (
                e.version,
                s.edit.captions.open,
                s.edit.captions.selected,
                s.edit.captions.drag,
                w.start,
                w.span,
                w.width.to_bits(),
            ),
            || cc_lane(s, w),
        ))
        .child(rune::memo(
            "editor-lanes",
            (
                status(s).version,
                s.snapshot.source_revision,
                s.snapshot.project_revision,
                s.edit.track,
                &s.edit.selected,
                &s.edit.drag,
                w.start,
                w.span,
                w.width.to_bits(),
            ),
            || {
                col()
                    .w_full()
                    .h(LANE * TRACKS as f32)
                    .children((0..TRACKS).rev().map(|track| lane(s, w, track)))
            },
        ))
        .child(
            el().absolute(GUTTER, TOOLS)
                .live_offset(&s.edit.live.head)
                .key("edit-playhead")
                .w(1.0)
                .h(height(s) - TOOLS)
                .fill(c(CYAN))
                .frame_motion(rune::Anim::INSTANT),
        )
        .child(
            el().absolute(GUTTER - 4.0, TOOLS)
                .live_offset(&s.edit.live.head)
                .w(9.0)
                .h(6.0)
                .fill(c(CYAN))
                .frame_motion(rune::Anim::INSTANT),
        )
}
