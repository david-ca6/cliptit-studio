#[path = "timeline_perf.rs"]
mod perf;

pub(super) use perf::TimelineIndex;

use super::*;
use cliptit_core::chat_buckets_in_range;
use rune::{Drag, Phase, Shape, memo};

const GUTTER: f32 = 160.0;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct LaneKey<'a> {
    project_id: &'a str,
    project_revision: u64,
    duration_ms: u64,
    is_demo: bool,
    start_ms: u64,
    end_ms: u64,
    width_bits: u32,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct ChatKey<'a> {
    lane: LaneKey<'a>,
    chat_delay_ms: i64,
}

#[cfg(test)]
thread_local! {
    pub(self) static HEADER_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(self) static WAVEFORM_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(self) static CHAT_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn zoom(s: &mut State, factor: f64) {
    if s.snapshot.project.duration_ms == 0 {
        return;
    }
    s.dispatch(
        json!({"command":"zoom","factor":1.0/factor,"anchor_ms":s.snapshot.transport.position_ms}),
    );
}

fn lane_header(title: &str, subtitle: &str, height: f32) -> El {
    let mut header = col()
        .w(GUTTER)
        .h(height)
        .px(16.0)
        .center_y()
        .gap(4.0)
        .fill(c(PANEL))
        .border_sides([0.0, 1.0, 0.0, 0.0], c(LINE))
        .child(
            label(title, if height < 30.0 { 10.0 } else { 11.0 }, INK)
                .truncate()
                .w_full(),
        );
    if height >= 30.0 && !subtitle.is_empty() {
        header = header.child(mono(subtitle, 9.0, MUTED).truncate().w_full());
    }
    header
}

fn lane(title: &str, subtitle: &str, height: f32, content: El) -> El {
    row()
        .w_full()
        .h(height)
        .border_sides([0.0, 0.0, 1.0, 0.0], c(LINE))
        .child(lane_header(title, subtitle, height))
        .child(content)
}

fn seek_surface(s: &State, key: &str, width: f32, height: f32) -> El {
    el().key(key)
        .w(width)
        .h(height)
        .clip_soft(0.0)
        .role("slider")
        .label("Timeline seek position")
        .focusable(true)
        .range_value(
            s.snapshot.transport.position_ms as f64,
            0.0,
            s.snapshot.project.duration_ms.max(1) as f64,
        )
        .on_set_value(|s: &mut State, value, _| s.seek(value.max(0.0) as u64))
        .on_step(|s: &mut State, steps, _| {
            s.seek(
                s.snapshot
                    .transport
                    .position_ms
                    .saturating_add_signed(steps as i64 * 1_000),
            )
        })
        .on_drag(|s: &mut State, d: &mut Drag, tx| {
            if matches!(d.phase, Phase::Down | Phase::Move | Phase::Up) && !d.cancelled() {
                let start = s.snapshot.timeline.start_ms;
                let end = s.snapshot.timeline.end_ms.max(start + 1);
                let ratio = (d.x / d.w.max(1.0)).clamp(0.0, 1.0);
                s.seek(start + (ratio as f64 * (end - start) as f64) as u64);
                tx.instant();
            }
        })
}

fn build_header_and_markers(s: &State, start: u64, end: u64, span: f64, graph_w: f32) -> El {
    #[cfg(test)]
    HEADER_BUILDS.with(|count| count.set(count.get() + 1));

    let x = |time: u64| ((time as f64 - start as f64) / span * graph_w as f64) as f32;
    let topbar = row()
        .w_full()
        .h(40.0)
        .px(16.0)
        .center_y()
        .gap(8.0)
        .fill(c(PANEL))
        .child(label("SOURCE TIMELINE", 10.0, INK).font(TextStyle::new(10.0, 600.0).tracking(1.2)))
        .child(
            mono(
                if s.snapshot.project.is_demo {
                    "/ SYNTHETIC ANALYSIS"
                } else {
                    "/ SOURCE TIME"
                },
                9.0,
                if s.snapshot.project.is_demo {
                    AMBER
                } else {
                    MUTED
                },
            )
            .truncate()
            .min_w(0.0),
        )
        .child(el().grow(1.0))
        .child(button("zoom-out", "-", false, |s| zoom(s, 2.0)))
        .child(mono(
            format!("{} visible", format_time(end - start)),
            10.0,
            MUTED,
        ))
        .child(button("zoom-in", "+", false, |s| zoom(s, 0.5)))
        .child(button("zoom-fit", "Fit", false, |s| {
            let duration = s.snapshot.project.duration_ms;
            if duration > 0 {
                s.dispatch(json!({"command":"set_zoom","start_ms":0,"end_ms":duration}));
            }
        }));

    let mut ruler = el().w(graph_w).h(26.0).fill(c("#14171b")).clip_soft(0.0);
    for i in 0..8 {
        let at = start + ((span * i as f64 / 8.0) as u64);
        let at_x = graph_w * i as f32 / 8.0;
        ruler = ruler.child(mono(format_time(at), 9.0, MUTED).absolute(at_x + 6.0, 8.0));
    }
    let ruler_row = row()
        .w_full()
        .h(26.0)
        .child(
            mono("TRACK / ANALYSIS", 9.0, MUTED)
                .truncate()
                .w(GUTTER)
                .h(26.0)
                .pl(16.0)
                .align_y(rune::Align::Center),
        )
        .child(ruler);

    let mut markers = el().w(graph_w).h(24.0).fill(c("#17191c")).clip_soft(0.0);
    for marker in &s.snapshot.project.markers {
        if marker.end_ms <= start || marker.start_ms >= end {
            continue;
        }
        let left = x(marker.start_ms).max(0.0);
        let right = x(marker.end_ms).min(graph_w);
        let at = marker.start_ms;
        if right > left {
            markers = markers.child(
                el().key(format!("marker-{}", marker.id))
                    .absolute(left, 3.0)
                    .w((right - left).max(5.0))
                    .h(18.0)
                    .radius(2.0)
                    .fill(c(AMBER).alpha(0.16))
                    .border(1.0, c(AMBER).alpha(0.4))
                    .clip_soft(0.0)
                    .on_press(move |s: &mut State| s.seek(at))
                    .child(
                        label(marker.label.clone(), 9.0, AMBER)
                            .truncate()
                            .w_full()
                            .px(5.0)
                            .align_y(rune::Align::Center),
                    ),
            );
        }
    }

    col()
        .w_full()
        .h(90.0)
        .child(topbar)
        .child(ruler_row)
        .child(lane("Clip candidates", "I / O", 24.0, markers))
}

fn build_waveform_lane_visual(s: &State, start: u64, end: u64, graph_w: f32) -> El {
    #[cfg(test)]
    WAVEFORM_BUILDS.with(|count| count.set(count.get() + 1));

    let project = &s.snapshot.project;
    let classes = if s.timeline_index.matches(&s.snapshot) {
        s.timeline_index
            .summarize_visible_classes(start, end, graph_w)
    } else {
        perf::summarize_visible_classes(&project.classifications, start, end, graph_w)
    };
    let mut waveform = Shape::new().stroke(vec![[0.0, 43.0], [graph_w, 43.0]], 0.5, c(LINE));

    for run in &classes.runs {
        let alpha = if run.is_unknown { 0.08 } else { 0.16 };
        waveform = waveform.rect(
            [run.left_px, 0.0, run.width_px, 86.0],
            c(run.color).alpha(alpha),
        );
    }

    let peaks = perf::select_waveform_peaks(project, end.saturating_sub(start), graph_w);
    let visible_peaks = perf::visible_waveform_slice(peaks, start, end);
    let columns = perf::project_waveform_columns(visible_peaks, start, end, graph_w);
    let wave_color = c(CYAN).alpha(0.85);
    for (index, (min, max)) in columns.iter().enumerate() {
        if max - min > 0.0001 {
            let top = 43.0 - max * 35.0;
            let bottom = 43.0 - min * 35.0;
            waveform = waveform.rect(
                [index as f32, top, 1.0, (bottom - top).max(1.0)],
                wave_color,
            );
        }
    }

    let legend_short = perf::format_class_legend_short(&classes);
    let legend_hover = perf::format_class_legend_hover(&classes);
    let mut header = lane_header("Audio waveform", "PEAKS / EVENT COLOR", 86.0);
    let legend_color = classes
        .legend
        .first()
        .map(|entry| entry.color)
        .unwrap_or(MUTED);
    header = header.child(
        mono(legend_short, 8.5, legend_color)
            .key("waveform-class-legend")
            .label(legend_hover.clone())
            .help(legend_hover)
            .truncate()
            .w(GUTTER - 32.0),
    );

    let mut wave_visual = el().w(graph_w).h(86.0).shape(waveform).clip_soft(0.0);
    if peaks.is_empty() {
        wave_visual = wave_visual.child(
            label("Generate a waveform from the source audio", 11.0, MUTED)
                .wrap_anywhere()
                .w((graph_w - 32.0).max(1.0))
                .absolute(16.0, 34.0),
        );
    }

    row()
        .w_full()
        .h(86.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], c(LINE))
        .child(header)
        .child(wave_visual)
}

fn build_chat_lanes_visual(s: &State, start: u64, end: u64, span: f64, graph_w: f32) -> El {
    #[cfg(test)]
    CHAT_BUILDS.with(|count| count.set(count.get() + 1));

    let x = |time: u64| ((time as f64 - start as f64) / span * graph_w as f64) as f32;
    let bucket_ms = ((span / 160.0) as u64).max(1_000);
    let visible = if s.timeline_index.matches(&s.snapshot) {
        s.timeline_index
            .chat_buckets_in_range(bucket_ms, s.snapshot.settings.chat_delay_ms, start, end)
            .unwrap_or_default()
    } else {
        chat_buckets_in_range(
            &s.snapshot.project,
            bucket_ms,
            s.snapshot.settings.chat_delay_ms,
            start,
            end,
        )
        .unwrap_or_default()
    };

    let mut container = col().w_full().h(96.0);
    for (title, color, unique) in [
        ("Chat activity", CYAN, false),
        ("Chat engagement", AMBER, true),
    ] {
        let max = visible
            .iter()
            .map(|b| {
                if unique {
                    b.unique_authors
                } else {
                    b.message_count
                }
            })
            .max()
            .unwrap_or(1)
            .max(1);
        let mut graph = Shape::new();
        let bar_color = c(color).alpha(0.6);
        for b in &visible {
            let count = if unique {
                b.unique_authors
            } else {
                b.message_count
            };
            let left = x(b.start_ms).max(0.0);
            let right = x(b.end_ms).min(graph_w);
            if count > 0 && right > left {
                let h = count as f32 / max as f32 * 34.0;
                graph = graph.rect(
                    [left, 43.0 - h, (right - left - 1.0).max(1.0), h],
                    bar_color,
                );
            }
        }
        container = container.child(lane(
            title,
            &format!(
                "{} / {:.1}s",
                if unique {
                    "UNIQUE CHATTERS"
                } else {
                    "MESSAGES"
                },
                bucket_ms as f64 / 1000.0
            ),
            48.0,
            el().w(graph_w).h(48.0).shape(graph).clip_soft(0.0),
        ));
    }
    container
}

fn build_navigator(duration: u64, start: u64, end: u64, graph_w: f32) -> El {
    let mut overview = Shape::new().rect([0.0, 0.0, graph_w, 16.0], c(SURFACE));
    if duration > 0 {
        overview = overview.rect(
            [
                start as f32 / duration as f32 * graph_w,
                2.0,
                (end - start) as f32 / duration as f32 * graph_w,
                12.0,
            ],
            c(CYAN).alpha(0.25),
        );
    }
    lane(
        "Navigator",
        "",
        16.0,
        el().key("navigator")
            .w(graph_w)
            .h(16.0)
            .shape(overview)
            .on_drag(|s: &mut State, d: &mut Drag, _| {
                if d.cancelled() {
                    return;
                }
                let duration = s.snapshot.project.duration_ms;
                let range = s
                    .snapshot
                    .timeline
                    .end_ms
                    .saturating_sub(s.snapshot.timeline.start_ms)
                    .min(duration);
                let center = ((d.x / d.w.max(1.0)).clamp(0.0, 1.0) * duration as f32) as u64;
                let start = center.saturating_sub(range / 2).min(duration - range);
                if range > 0 {
                    s.dispatch(json!({"command":"set_zoom","start_ms":start,"end_ms":start+range}));
                }
            }),
    )
}

fn build_grid(graph_w: f32) -> El {
    let mut grid = Shape::new();
    let line_color = c(LINE);
    for i in 0..=8 {
        let at_x = graph_w * i as f32 / 8.0;
        grid = grid.stroke(vec![[at_x, 0.0], [at_x, 224.0]], 0.5, line_color);
    }
    el().absolute(GUTTER, 40.0).w(graph_w).h(232.0).shape(grid)
}

fn playhead_overlay(s: &State, start: u64, end: u64, span: f64, graph_w: f32) -> El {
    let x = |time: u64| ((time as f64 - start as f64) / span * graph_w as f64) as f32;
    let mut overlay = Shape::new();
    if let Some(selection) = s.snapshot.selection
        && selection.end_ms > start
        && selection.start_ms < end
    {
        let left = x(selection.start_ms).max(0.0);
        let right = x(selection.end_ms).min(graph_w);
        if right > left {
            overlay = overlay.rect([left, 0.0, right - left, 232.0], c(AMBER).alpha(0.08));
        }
    }
    let head = x(s.snapshot.transport.position_ms);
    if (0.0..=graph_w).contains(&head) {
        let cyan = c(CYAN);
        overlay = overlay
            .stroke(vec![[head, 0.0], [head, 232.0]], 1.0, cyan)
            .fill(
                vec![[head - 5.0, 0.0], [head + 5.0, 0.0], [head, 7.0]],
                cyan,
            );
    }
    el().key("playhead")
        .absolute(GUTTER, 40.0)
        .w(graph_w)
        .h(232.0)
        .shape(overlay)
}

pub(super) fn view(s: &State, width: f32) -> El {
    let duration = s.snapshot.project.duration_ms;
    let start = s.snapshot.timeline.start_ms;
    let end = s.snapshot.timeline.end_ms.max(start + 1);
    let span = (end - start) as f64;
    let graph_w = (width - GUTTER).max(1.0);
    let lane_key = LaneKey {
        project_id: &s.snapshot.project.id,
        project_revision: s.snapshot.project_revision,
        duration_ms: duration,
        is_demo: s.snapshot.project.is_demo,
        start_ms: start,
        end_ms: end,
        width_bits: width.to_bits(),
    };
    let chat_key = ChatKey {
        lane: lane_key,
        chat_delay_ms: s.snapshot.settings.chat_delay_ms,
    };

    let header_and_markers = memo("timeline-header-and-markers", lane_key, || {
        build_header_and_markers(s, start, end, span, graph_w)
    });
    let waveform_visual = memo("timeline-waveform-lane", lane_key, || {
        build_waveform_lane_visual(s, start, end, graph_w)
    });
    let waveform_lane = col()
        .w_full()
        .h(86.0)
        .child(waveform_visual)
        .child(seek_surface(s, "waveform", graph_w, 86.0).absolute(GUTTER, 0.0));

    let chat_visual = memo("timeline-chat-lanes", chat_key, || {
        build_chat_lanes_visual(s, start, end, span, graph_w)
    });
    let chat_lanes = col()
        .w_full()
        .h(96.0)
        .child(chat_visual)
        .child(seek_surface(s, "activity", graph_w, 48.0).absolute(GUTTER, 0.0))
        .child(seek_surface(s, "engagement", graph_w, 48.0).absolute(GUTTER, 48.0));

    let navigator = memo("timeline-navigator", lane_key, || {
        build_navigator(duration, start, end, graph_w)
    });
    let grid = memo("timeline-grid", width.to_bits(), || build_grid(graph_w));

    col()
        .key("timeline")
        .w_full()
        .h(310.0)
        .fill(c(BG))
        .border_sides([1.0, 0.0, 0.0, 0.0], c(LINE))
        .child(header_and_markers)
        .child(waveform_lane)
        .child(chat_lanes)
        .child(navigator)
        .child(grid)
        .child(playhead_overlay(s, start, end, span, graph_w))
}
