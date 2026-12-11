#[path = "timeline_perf.rs"]
pub(super) mod perf;
#[path = "thumbnails.rs"]
mod thumbnails;

pub(super) use perf::TimelineIndex;
pub(super) use thumbnails::ThumbnailStrip;

use super::*;
use cliptit_core::{Marker, chat_buckets_in_range};
use rune::{Drag, Phase, Shape, SurfaceFit, memo};

const GUTTER: f32 = 160.0;
const TOPBAR_H: f32 = 36.0;
const RULER_H: f32 = 24.0;
const MARKERS_H: f32 = 26.0;
const THUMBS_H: f32 = thumbnails::STRIP_HEIGHT;
const THUMB_RETRY_W: f32 = 58.0;
const THUMB_RETRY_H: f32 = 22.0;
const WAVEFORM_H: f32 = 68.0;
const AUDIO_EVENTS_H: f32 = 38.0;
const CHAT_H: f32 = 36.0;
const SEARCH_H: f32 = 30.0;
const NAV_H: f32 = 16.0;

const TRACKS_TOP: f32 = TOPBAR_H;
const TRACKS_H: f32 =
    RULER_H + MARKERS_H + THUMBS_H + WAVEFORM_H + AUDIO_EVENTS_H + CHAT_H + SEARCH_H;
pub(super) const TIMELINE_HEIGHT: f32 = TOPBAR_H + TRACKS_H + NAV_H;

const _: () = assert!(TIMELINE_HEIGHT == 320.0);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct LaneKey<'a> {
    project_id: &'a str,
    source_revision: u64,
    duration_ms: u64,
    is_demo: bool,
    start_ms: u64,
    end_ms: u64,
    width_bits: u32,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct ThumbKey<'a> {
    lane: LaneKey<'a>,
    thumb_revision: u64,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct ChatKey<'a> {
    lane: LaneKey<'a>,
    chat_delay_ms: i64,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct SearchKey<'a> {
    lane: LaneKey<'a>,
    chat_delay_ms: i64,
    source_filter: &'a str,
    query: &'a str,
}

#[cfg(test)]
thread_local! {
    pub(self) static HEADER_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(self) static THUMB_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(self) static WAVEFORM_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(self) static AUDIO_EVENTS_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(self) static CHAT_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(self) static SEARCH_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn zoom(s: &mut State, factor: f64) {
    if s.snapshot.project.duration_ms == 0 {
        return;
    }
    s.dispatch(
        json!({"command":"zoom","factor":1.0/factor,"anchor_ms":s.snapshot.transport.position_ms}),
    );
}

/// Validate a strict `#RRGGBB` marker color.
fn parse_hex_rgb(raw: &str) -> Option<Color> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() != 7 || bytes[0] != b'#' || !bytes[1..].iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    rune::color::hex(trimmed)
}

/// Resolve a validated `#RRGGBB` marker accent color, falling back to `AMBER`.
fn resolve_marker_color(color: Option<&str>) -> Color {
    color.and_then(parse_hex_rgb).unwrap_or_else(|| c(AMBER))
}

/// Return the optional `#RRGGBB` color attached to a marker.
fn marker_color_hex(marker: &Marker) -> Option<&str> {
    marker.color.as_deref()
}

fn lane_header(title: &str, subtitle: &str, height: f32) -> El {
    let mut header = col()
        .w(GUTTER)
        .h(height)
        .px(14.0)
        .center_y()
        .gap(2.0)
        .fill(c(PANEL))
        .border_sides([0.0, 1.0, 0.0, 0.0], c(LINE))
        .child(
            label(title, if height < 28.0 { 10.0 } else { 10.5 }, INK)
                .truncate()
                .w_full(),
        );
    if height >= 26.0 && !subtitle.is_empty() {
        header = header.child(mono(subtitle, 8.5, MUTED).truncate().w_full());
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

fn seek_surface(
    s: &State,
    key: &'static str,
    a11y_label: &'static str,
    width: f32,
    height: f32,
) -> El {
    el().key(key)
        .w(width)
        .h(height)
        .clip_soft(0.0)
        .role("slider")
        .label(a11y_label)
        .focusable(true)
        .focus_on_press()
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
        .on_drag(move |s: &mut State, d: &mut Drag, tx| {
            if matches!(d.phase, Phase::Down | Phase::Move | Phase::Up) && !d.cancelled() {
                if d.phase == Phase::Down {
                    tx.focus(key, false);
                }
                let start = s.snapshot.timeline.start_ms;
                let end = s.snapshot.timeline.end_ms.max(start + 1);
                let ratio = (d.x / d.w.max(1.0)).clamp(0.0, 1.0);
                s.seek(start + (ratio as f64 * (end - start) as f64) as u64);
                tx.instant();
            }
        })
}

fn build_topbar_and_ruler_visual(s: &State, start: u64, end: u64, span: f64, graph_w: f32) -> El {
    #[cfg(test)]
    HEADER_BUILDS.with(|count| count.set(count.get() + 1));

    let loaded = s.snapshot.project.duration_ms > 0;
    let topbar = row()
        .w_full()
        .h(TOPBAR_H)
        .px(14.0)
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
        .child(action_button("zoom-out", "-", false, loaded, |s| {
            zoom(s, 2.0)
        }))
        .child(mono(
            if loaded {
                format!("{} visible", format_time(end - start))
            } else {
                "No source".into()
            },
            10.0,
            MUTED,
        ))
        .child(action_button("zoom-in", "+", false, loaded, |s| {
            zoom(s, 0.5)
        }))
        .child(action_button("zoom-fit", "Fit", false, loaded, |s| {
            let duration = s.snapshot.project.duration_ms;
            if duration > 0 {
                s.dispatch(json!({"command":"set_zoom","start_ms":0,"end_ms":duration}));
            }
        }));

    let mut ruler = el().w(graph_w).h(RULER_H).fill(c("#14171b")).clip_soft(0.0);
    for i in 0..if loaded { 8 } else { 0 } {
        let at = start + ((span * i as f64 / 8.0) as u64);
        let at_x = graph_w * i as f32 / 8.0;
        ruler = ruler.child(mono(format_time(at), 9.0, MUTED).absolute(at_x + 6.0, 7.0));
    }
    let ruler_row = row()
        .w_full()
        .h(RULER_H)
        .border_sides([0.0, 0.0, 1.0, 0.0], c(LINE))
        .child(
            mono("TRACK / ANALYSIS", 9.0, MUTED)
                .truncate()
                .w(GUTTER)
                .h(RULER_H)
                .pl(14.0)
                .fill(c(PANEL))
                .border_sides([0.0, 1.0, 0.0, 0.0], c(LINE))
                .align_y(rune::Align::Center),
        )
        .child(ruler);

    col()
        .w_full()
        .h(TOPBAR_H + RULER_H)
        .child(topbar)
        .child(ruler_row)
}

fn build_markers_overlay(
    s: &State,
    duration: u64,
    start: u64,
    end: u64,
    span: f64,
    graph_w: f32,
) -> El {
    let x = |time: u64| ((time as f64 - start as f64) / span * graph_w as f64) as f32;
    let mut overlay = el().w(graph_w).h(MARKERS_H).clip_soft(0.0);

    // Limit each label to the space before the next marker. Paint the full
    // range even if a bookmark falls inside it. Keep the tooltip and hit area.
    let mut visible = s
        .snapshot
        .project
        .markers
        .iter()
        .filter(|marker| {
            if marker.is_point() {
                marker.start_ms >= start
                    && (marker.start_ms < end || (end == duration && marker.start_ms == end))
            } else {
                marker.end_ms > start && marker.start_ms < end
            }
        })
        .collect::<Vec<_>>();
    visible.sort_by_key(|m| (m.start_ms, m.is_point()));
    for (index, &marker) in visible.iter().enumerate() {
        let is_point = marker.is_point();
        let next_left = visible.get(index + 1).map_or(graph_w, |next| {
            x(next.start_ms) - if next.is_point() { 8.0 } else { 2.0 }
        });

        let accent = resolve_marker_color(marker_color_hex(marker));
        let key = format!("timeline-marker-{}", marker.id);
        let focus_key = key.clone();
        let press_id = marker.id.clone();
        let edit_id = marker.id.clone();
        let trimmed_label = marker.label.trim();
        let a11y_label = if trimmed_label.is_empty() {
            if is_point {
                format!("Point marker at {}", format_time(marker.start_ms))
            } else {
                format!(
                    "Range marker {} to {}",
                    format_time(marker.start_ms),
                    format_time(marker.end_ms)
                )
            }
        } else {
            trimmed_label.to_string()
        };
        let help_text = if is_point {
            format!("{} ({})", a11y_label, format_time(marker.start_ms))
        } else {
            format!(
                "{} ({} - {})",
                a11y_label,
                format_time(marker.start_ms),
                format_time(marker.end_ms)
            )
        };

        if is_point {
            let center_x = x(marker.start_ms).clamp(0.0, graph_w);
            let pin_w = 12.0_f32;
            let pin_left = (center_x - pin_w / 2.0).clamp(0.0, (graph_w - pin_w).max(0.0));
            let diamond = Shape::new()
                .fill(
                    vec![[6.0, 2.0], [11.0, 7.0], [6.0, 12.0], [1.0, 7.0]],
                    accent,
                )
                .stroke(vec![[6.0, 12.0], [6.0, 19.0]], 1.5, accent.alpha(0.85));

            let chip_max_w = (next_left - pin_left).max(pin_w);
            let has_text = !trimmed_label.is_empty() && chip_max_w >= 34.0;
            let item_w = if has_text {
                ((trimmed_label.len() as f32 * 5.6) + 22.0).clamp(pin_w, chip_max_w.min(136.0))
            } else {
                pin_w
            };
            let mut item = row()
                .key(key)
                .role("button")
                .label(a11y_label)
                .help(help_text)
                .focusable(true)
                .focus_on_press()
                .absolute(pin_left, 3.0)
                .w(item_w)
                .h(20.0)
                .center_y()
                .gap(3.0)
                .radius(2.0)
                .fill(if has_text {
                    accent.alpha(0.14)
                } else {
                    Color::TRANSPARENT
                })
                .border(if has_text { 1.0 } else { 0.0 }, accent.alpha(0.45))
                .clip_soft(0.0)
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.seek_marker(&press_id);
                    tx.focus(focus_key.clone(), false);
                })
                .on_double_press(move |s: &mut State, tx: &mut Tx| {
                    s.edit_marker(&edit_id, tx);
                })
                .child(el().size(pin_w, 20.0).shape(diamond));

            if has_text && item_w > pin_w + 14.0 {
                item = item.child(
                    text(trimmed_label)
                        .font(TextStyle::new(9.0, 500.0))
                        .color(accent)
                        .truncate()
                        .grow(1.0)
                        .min_w(0.0)
                        .pr(4.0),
                );
            }
            overlay = overlay.child(item);
        } else {
            let left = x(marker.start_ms).max(0.0);
            let right = x(marker.end_ms).min(graph_w);
            if right > left {
                let width = (right - left).max(6.0).min((graph_w - left).max(1.0));
                let mut item = el()
                    .key(key)
                    .role("button")
                    .label(a11y_label)
                    .help(help_text)
                    .focusable(true)
                    .focus_on_press()
                    .absolute(left, 3.0)
                    .w(width)
                    .h(20.0)
                    .radius(2.0)
                    .fill(accent.alpha(0.18))
                    .border(1.0, accent.alpha(0.55))
                    .clip_soft(0.0)
                    .on_press(move |s: &mut State, tx: &mut Tx| {
                        s.seek_marker(&press_id);
                        tx.focus(focus_key.clone(), false);
                    })
                    .on_double_press(move |s: &mut State, tx: &mut Tx| {
                        s.edit_marker(&edit_id, tx);
                    });
                let label_width = width.min(next_left - left);
                if !trimmed_label.is_empty() && label_width >= 34.0 {
                    item = item.child(
                        text(trimmed_label)
                            .font(TextStyle::new(9.0, 500.0))
                            .color(accent)
                            .truncate()
                            .w(label_width)
                            .px(5.0)
                            .align_y(rune::Align::Center),
                    );
                }
                overlay = overlay.child(item);
            }
        }
    }

    overlay
}

fn build_markers_lane_base(graph_w: f32) -> El {
    lane(
        "Markers",
        "M / I-O",
        MARKERS_H,
        el().w(graph_w).h(MARKERS_H).fill(c("#17191c")),
    )
}

fn build_thumbnails_lane_visual(s: &State, start: u64, end: u64, graph_w: f32) -> El {
    #[cfg(test)]
    THUMB_BUILDS.with(|count| count.set(count.get() + 1));

    let duration = s.snapshot.project.duration_ms;
    let status = s.thumbnails.status();
    let (step_ms, slots) = thumbnails::plan_slots(duration, start, end, graph_w);

    let subtitle = match status {
        thumbnails::StripStatus::NoMedia { is_demo: true } => "DEMO / NO VIDEO".to_string(),
        thumbnails::StripStatus::NoMedia { is_demo: false } => "NO VIDEO".to_string(),
        thumbnails::StripStatus::Unavailable(_) => "UNAVAILABLE".to_string(),
        thumbnails::StripStatus::Active => {
            if step_ms > 0 {
                format!("FRAMES / {:.1}s", step_ms as f64 / 1_000.0)
            } else if s.thumbnails.is_loading() {
                "LOADING FRAMES".to_string()
            } else {
                "SOURCE FRAMES".to_string()
            }
        }
    };

    let mut strip = el()
        .w(graph_w)
        .h(THUMBS_H)
        .fill(c("#121519"))
        .clip_soft(0.0);

    match status {
        thumbnails::StripStatus::NoMedia { is_demo } => {
            let msg = if *is_demo {
                "Synthetic demo has no video file. Import local media or a VOD to preview timeline frames."
            } else {
                "No video attached. Import local media or a VOD to preview timeline frames."
            };
            strip = strip.child(
                label(msg, 10.5, MUTED)
                    .key("timeline-thumbnails-status")
                    .truncate()
                    .w((graph_w - 28.0).max(1.0))
                    .absolute(14.0, 15.0),
            );
        }
        thumbnails::StripStatus::Unavailable(reason) => {
            let status_w = (graph_w - 28.0 - THUMB_RETRY_W - 12.0).max(1.0);
            strip = strip.child(
                label(reason.clone(), 10.5, AMBER)
                    .key("timeline-thumbnails-status")
                    .truncate()
                    .w(status_w)
                    .absolute(14.0, 15.0),
            );
        }
        thumbnails::StripStatus::Active => {
            let mut decoded_count = 0usize;
            for (idx, slot) in slots.iter().enumerate() {
                let mut tile = el()
                    .key(format!("timeline-thumb-slot-{idx}"))
                    .absolute(slot.left_px, 3.0)
                    .w(slot.width_px)
                    .h(thumbnails::TILE_HEIGHT)
                    .fill(c("#181c22"))
                    .border(0.5, c(LINE).alpha(0.75))
                    .clip_soft(0.0);
                if let Some(pixels) = s.thumbnails.pixels_for_slot(slot) {
                    decoded_count += 1;
                    tile = tile.pixels_fit(pixels, SurfaceFit::Fill);
                }
                strip = strip.child(tile);
            }
            if slots.is_empty() {
                strip = strip.child(
                    label("No video frames in visible range.", 10.5, MUTED)
                        .key("timeline-thumbnails-status")
                        .truncate()
                        .w((graph_w - 28.0).max(1.0))
                        .absolute(14.0, 15.0),
                );
            } else if decoded_count == 0 {
                strip = strip.child(
                    mono("Decoding video frames...", 9.5, MUTED)
                        .key("timeline-thumbnails-status")
                        .truncate()
                        .w((graph_w - 28.0).max(1.0))
                        .absolute(14.0, 16.0),
                );
            }
        }
    }

    lane("Video preview", &subtitle, THUMBS_H, strip)
}

fn build_waveform_lane_visual(s: &State, start: u64, end: u64, graph_w: f32) -> El {
    #[cfg(test)]
    WAVEFORM_BUILDS.with(|count| count.set(count.get() + 1));

    let project = &s.snapshot.project;
    let mid_y = WAVEFORM_H * 0.5;
    let peak_scale = (WAVEFORM_H * 0.5) - 5.0;
    let mut waveform = Shape::new().stroke(vec![[0.0, mid_y], [graph_w, mid_y]], 0.5, c(LINE));

    let peaks = perf::select_waveform_peaks(project, end.saturating_sub(start), graph_w);
    let visible_peaks = perf::visible_waveform_slice(peaks, start, end);
    let columns = perf::project_waveform_columns(visible_peaks, start, end, graph_w);
    let wave_color = c(CYAN).alpha(0.9);
    for (index, (min, max)) in columns.iter().enumerate() {
        if max - min > 0.0001 {
            let top = mid_y - max * peak_scale;
            let bottom = mid_y - min * peak_scale;
            waveform = waveform.rect(
                [index as f32, top, 1.0, (bottom - top).max(1.0)],
                wave_color,
            );
        }
    }

    let subtitle = match project.audio_sample_rate {
        Some(rate) => format!("PEAKS / {:.1} kHz", rate as f64 / 1_000.0),
        None => "AUDIO PEAKS".to_string(),
    };

    let mut wave_visual = el()
        .w(graph_w)
        .h(WAVEFORM_H)
        .fill(c("#111418"))
        .shape(waveform)
        .clip_soft(0.0);
    if peaks.is_empty() {
        wave_visual = wave_visual.child(
            label("Generate a waveform from the source audio", 10.5, MUTED)
                .truncate()
                .w((graph_w - 28.0).max(1.0))
                .absolute(14.0, (WAVEFORM_H - 14.0) * 0.5),
        );
    }

    lane("Audio waveform", &subtitle, WAVEFORM_H, wave_visual)
}

fn build_audio_events_lane_visual(s: &State, start: u64, end: u64, graph_w: f32) -> El {
    #[cfg(test)]
    AUDIO_EVENTS_BUILDS.with(|count| count.set(count.get() + 1));

    let project = &s.snapshot.project;
    let provenance = perf::audio_class_provenance(project);
    let classes = if s.timeline_index.matches(&s.snapshot) {
        s.timeline_index
            .summarize_visible_classes(start, end, graph_w)
    } else {
        perf::summarize_visible_classes(&project.classifications, start, end, graph_w)
    };

    let prov_badge = provenance.badge_text();
    let prov_detail = provenance.detail_text();
    let prov_color = match provenance {
        perf::AudioClassProvenance::Demo => AMBER,
        perf::AudioClassProvenance::Model { .. } => CYAN,
        perf::AudioClassProvenance::Missing | perf::AudioClassProvenance::ImportedUnattributed => {
            MUTED
        }
    };

    let legend_short = if matches!(provenance, perf::AudioClassProvenance::Missing) {
        "No classifications".to_string()
    } else {
        perf::format_class_legend_short(&classes)
    };
    let legend_hover = perf::format_class_legend_hover_with_provenance(&classes, &provenance);
    let legend_color = classes
        .legend
        .first()
        .map(|entry| entry.color)
        .unwrap_or(MUTED);

    let header = col()
        .w(GUTTER)
        .h(AUDIO_EVENTS_H)
        .px(14.0)
        .center_y()
        .gap(1.0)
        .fill(c(PANEL))
        .border_sides([0.0, 1.0, 0.0, 0.0], c(LINE))
        .child(
            row()
                .w_full()
                .gap(4.0)
                .center_y()
                .justify_between()
                .child(label("Audio events", 10.0, INK).truncate().min_w(0.0))
                .child(
                    mono(prov_badge, 7.5, prov_color)
                        .key("timeline-audio-events-provenance")
                        .label(prov_detail.clone())
                        .help(prov_detail)
                        .truncate(),
                ),
        )
        .child(
            mono(legend_short, 8.5, legend_color)
                .key("timeline-audio-events-legend")
                .label(legend_hover.clone())
                .help(legend_hover)
                .truncate()
                .w(GUTTER - 28.0),
        );

    let mut shape = Shape::new();
    let mut inline_labels: Vec<El> = Vec::new();
    for (idx, run) in classes.runs.iter().enumerate() {
        let base = c(run.color);
        if run.is_unknown {
            shape = shape
                .rect(
                    [run.left_px, AUDIO_EVENTS_H - 13.0, run.width_px, 10.0],
                    base.alpha(0.24),
                )
                .rect(
                    [run.left_px, AUDIO_EVENTS_H - 13.0, run.width_px, 1.5],
                    base.alpha(0.55),
                );
        } else {
            let body_alpha = 0.22 + 0.24 * run.confidence.clamp(0.0, 1.0);
            shape = shape
                .rect([run.left_px, 4.0, run.width_px, 3.0], base.alpha(0.95))
                .rect(
                    [run.left_px, 7.0, run.width_px, AUDIO_EVENTS_H - 11.0],
                    base.alpha(body_alpha),
                )
                .rect(
                    [run.left_px, 4.0, 1.0, AUDIO_EVENTS_H - 8.0],
                    base.alpha(0.65),
                );
        }

        // Inline labels are strictly bounded by run.width_px >= 56.0 (at most ~23 at 1320px).
        if run.width_px >= 56.0 {
            let text_label = if !run.is_unknown && run.width_px >= 98.0 {
                format!("{} {:.0}%", run.class_name, run.confidence * 100.0)
            } else {
                run.class_name.clone()
            };
            let label_w = (run.width_px - 10.0).max(1.0);
            inline_labels.push(
                row()
                    .key(format!("timeline-audio-event-label-{idx}"))
                    .absolute(run.left_px + 5.0, 11.0)
                    .w(label_w)
                    .h(16.0)
                    .center_y()
                    .gap(4.0)
                    .clip_soft(0.0)
                    .child(el().size(5.0, 5.0).radius(1.0).fill(base))
                    .child(
                        label(text_label, 9.0, if run.is_unknown { MUTED } else { INK })
                            .truncate()
                            .grow(1.0)
                            .min_w(0.0),
                    ),
            );
        }
    }

    let mut content = el()
        .w(graph_w)
        .h(AUDIO_EVENTS_H)
        .fill(c("#13161b"))
        .shape(shape)
        .clip_soft(0.0)
        .children(inline_labels);

    if project.classifications.is_empty() {
        content = content.child(
            label(
                "No audio classifications yet. Run Audio classes (YAMNet) to detect events.",
                10.0,
                MUTED,
            )
            .key("timeline-audio-events-status")
            .truncate()
            .w((graph_w - 28.0).max(1.0))
            .absolute(14.0, 12.0),
        );
    } else if classes.runs.is_empty() {
        content = content.child(
            label(
                "No classified audio events in the visible range.",
                10.0,
                MUTED,
            )
            .key("timeline-audio-events-status")
            .truncate()
            .w((graph_w - 28.0).max(1.0))
            .absolute(14.0, 12.0),
        );
    }

    row()
        .w_full()
        .h(AUDIO_EVENTS_H)
        .border_sides([0.0, 0.0, 1.0, 0.0], c(LINE))
        .child(header)
        .child(content)
}

fn build_chat_activity_visual(s: &State, start: u64, end: u64, span: f64, graph_w: f32) -> El {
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

    let max = visible
        .iter()
        .map(|b| b.message_count)
        .max()
        .unwrap_or(1)
        .max(1);
    let mut graph = Shape::new();
    let bar_color = c(CYAN).alpha(0.65);
    let max_bar_h = CHAT_H - 10.0;
    for b in &visible {
        let count = b.message_count;
        let left = x(b.start_ms).max(0.0);
        let right = x(b.end_ms).min(graph_w);
        if count > 0 && right > left {
            let h = (count as f32 / max as f32 * max_bar_h).max(1.5);
            graph = graph.rect(
                [left, CHAT_H - 4.0 - h, (right - left - 1.0).max(1.0), h],
                bar_color,
            );
        }
    }

    lane(
        "Chat activity",
        &format!("MESSAGES / {:.1}s", bucket_ms as f64 / 1_000.0),
        CHAT_H,
        el().w(graph_w)
            .h(CHAT_H)
            .fill(c("#111418"))
            .shape(graph)
            .clip_soft(0.0),
    )
}

fn build_search_hits_visual(s: &State, start: u64, end: u64, graph_w: f32) -> El {
    #[cfg(test)]
    SEARCH_BUILDS.with(|count| count.set(count.get() + 1));

    let query = s.search.text.trim();
    let hits = s.timeline_index.summarize_visible_search_hits(
        &s.snapshot,
        query,
        s.source_filter,
        start,
        end,
        graph_w,
    );

    let filter_tag = match s.source_filter {
        "transcript" => "TRANSCRIPT",
        "chat" => "CHAT",
        _ => "ALL",
    };
    let (subtitle, subtitle_color) = if !hits.active {
        ("INACTIVE".to_string(), MUTED)
    } else if hits.total_hits == 0 {
        (format!("0 HITS / {filter_tag}"), AMBER)
    } else {
        (format!("{} HITS / {filter_tag}", hits.total_hits), CYAN)
    };

    let header = col()
        .w(GUTTER)
        .h(SEARCH_H)
        .px(14.0)
        .center_y()
        .gap(1.0)
        .fill(c(PANEL))
        .border_sides([0.0, 1.0, 0.0, 0.0], c(LINE))
        .child(label("Search hits", 10.0, INK).truncate().w_full())
        .child(
            mono(subtitle, 8.5, subtitle_color)
                .key("timeline-search-status")
                .truncate()
                .w_full(),
        );

    let mut graph = Shape::new();
    for col_hit in &hits.columns {
        let px = col_hit.x_px as f32;
        match (col_hit.transcript_count > 0, col_hit.chat_count > 0) {
            (true, true) => {
                graph = graph
                    .rect([px, 4.0, 2.0, 11.0], c(CYAN).alpha(0.95))
                    .rect([px, 15.0, 2.0, 11.0], c(AMBER).alpha(0.95));
            }
            (true, false) => {
                let h = (12.0 + (col_hit.transcript_count.min(6) as f32) * 2.0).min(22.0);
                graph = graph.rect([px, (SEARCH_H - h) * 0.5, 2.0, h], c(CYAN).alpha(0.92));
            }
            (false, true) => {
                let h = (12.0 + (col_hit.chat_count.min(6) as f32) * 2.0).min(22.0);
                graph = graph.rect([px, (SEARCH_H - h) * 0.5, 2.0, h], c(AMBER).alpha(0.92));
            }
            (false, false) => {}
        }
    }

    let mut base_graph = el()
        .w(graph_w)
        .h(SEARCH_H)
        .fill(c("#14171c"))
        .shape(graph)
        .clip_soft(0.0);

    if !hits.active {
        base_graph = base_graph.child(
            label(
                "Search source text (Cmd+F) to mark hits on the timeline.",
                9.5,
                MUTED,
            )
            .key("timeline-search-empty")
            .truncate()
            .w((graph_w - 28.0).max(1.0))
            .absolute(14.0, 8.0),
        );
    } else if hits.total_hits == 0 {
        base_graph = base_graph.child(
            label(format!("No matching hits for \"{query}\"."), 9.5, MUTED)
                .key("timeline-search-empty")
                .truncate()
                .w((graph_w - 28.0).max(1.0))
                .absolute(14.0, 8.0),
        );
    } else if hits.visible_hits == 0 {
        base_graph = base_graph.child(
            label(
                format!(
                    "0 hits in visible range ({} total - zoom out or press Fit).",
                    hits.total_hits
                ),
                9.5,
                MUTED,
            )
            .key("timeline-search-empty")
            .truncate()
            .w((graph_w - 28.0).max(1.0))
            .absolute(14.0, 8.0),
        );
    }

    row()
        .w_full()
        .h(SEARCH_H)
        .border_sides([0.0, 0.0, 1.0, 0.0], c(LINE))
        .child(header)
        .child(base_graph)
}

fn build_search_hits_pins(s: &State, start: u64, end: u64, graph_w: f32) -> El {
    let query = s.search.text.trim();
    let hits = s.timeline_index.summarize_visible_search_hits(
        &s.snapshot,
        query,
        s.source_filter,
        start,
        end,
        graph_w,
    );

    let mut pins_overlay = el().w(graph_w).h(SEARCH_H).clip_soft(0.0);
    for (idx, cluster) in hits.clusters.iter().enumerate() {
        let seek_ms = cluster.seek_ms;
        let pin_w = 8.0_f32;
        let pin_left = (cluster.center_px - pin_w * 0.5).clamp(0.0, (graph_w - pin_w).max(0.0));
        let accent = match (cluster.has_transcript, cluster.has_chat) {
            (true, true) => c("#e4f4f8"),
            (true, false) => c(CYAN),
            (false, true) => c(AMBER),
            (false, false) => c(CYAN),
        };
        let source_desc = match (cluster.has_transcript, cluster.has_chat) {
            (true, true) => "Transcript + Chat",
            (true, false) => "Transcript",
            (false, true) => "Chat",
            (false, false) => "Hit",
        };
        let detail = if cluster.count > 1 {
            format!(
                "{} ({} hits, {}): {}",
                format_time(seek_ms),
                cluster.count,
                source_desc,
                cluster.preview_text
            )
        } else if let Some(author) = &cluster.author {
            format!(
                "{} ({} / {}): {}",
                format_time(seek_ms),
                source_desc,
                author,
                cluster.preview_text
            )
        } else {
            format!(
                "{} ({}): {}",
                format_time(seek_ms),
                source_desc,
                cluster.preview_text
            )
        };
        let pin_shape = Shape::new()
            .fill(vec![[4.0, 3.0], [7.0, 6.0], [4.0, 9.0], [1.0, 6.0]], accent)
            .rect([3.25, 9.0, 1.5, SEARCH_H - 13.0], accent.alpha(0.85));

        pins_overlay = pins_overlay.child(
            el().key(format!("timeline-search-hit-{idx}"))
                .role("button")
                .label(detail.clone())
                .help(detail)
                .focusable(true)
                .focus_on_press()
                .absolute(pin_left, 0.0)
                .w(pin_w)
                .h(SEARCH_H)
                .shape(pin_shape)
                .hover(accent.alpha(0.22))
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.seek(seek_ms);
                    tx.focus("timeline-search-hits", false);
                }),
        );
    }

    pins_overlay
}

fn build_navigator(duration: u64, start: u64, end: u64, graph_w: f32) -> El {
    let mut overview = Shape::new().rect([0.0, 0.0, graph_w, NAV_H], c(SURFACE));
    if duration > 0 {
        overview = overview.rect(
            [
                start as f32 / duration as f32 * graph_w,
                2.0,
                ((end - start) as f32 / duration as f32 * graph_w).max(4.0),
                NAV_H - 4.0,
            ],
            c(CYAN).alpha(0.25),
        );
    }
    lane(
        "Navigator",
        "",
        NAV_H,
        el().key("timeline-navigator")
            .role("group")
            .label("Timeline viewport navigator")
            .focusable(true)
            .focus_on_press()
            .w(graph_w)
            .h(NAV_H)
            .shape(overview)
            .on_drag(|s: &mut State, d: &mut Drag, tx| {
                if d.cancelled() {
                    return;
                }
                if d.phase == Phase::Down {
                    tx.focus("timeline-navigator", false);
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
    let line_color = c(LINE).alpha(0.65);
    for i in 0..=8 {
        let at_x = graph_w * i as f32 / 8.0;
        grid = grid.stroke(vec![[at_x, 0.0], [at_x, TRACKS_H]], 0.5, line_color);
    }
    el().absolute(GUTTER, TRACKS_TOP)
        .w(graph_w)
        .h(TRACKS_H)
        .shape(grid)
}

fn playhead_overlay(s: &State, start: u64, end: u64, span: f64, graph_w: f32) -> El {
    let x = |time: u64| ((time as f64 - start as f64) / span * graph_w as f64) as f32;
    let mut overlay = Shape::new();
    let pending = s.snapshot.pending_in_ms.map(|anchor| {
        let now = s.snapshot.transport.position_ms;
        cliptit_core::TimeRange {
            start_ms: anchor.min(now),
            end_ms: anchor.max(now),
        }
    });
    if let Some(selection) = s.snapshot.selection.or(pending)
        && selection.end_ms > start
        && selection.start_ms < end
    {
        let left = x(selection.start_ms).max(0.0);
        let right = x(selection.end_ms).min(graph_w);
        if right > left {
            overlay = overlay.rect([left, 0.0, right - left, TRACKS_H], c(AMBER).alpha(0.13));
        }
    }
    for in_ms in s.snapshot.pending_in_ms.into_iter().chain(
        s.snapshot
            .selection
            .into_iter()
            .flat_map(|r| [r.start_ms, r.end_ms]),
    ) {
        let in_x = x(in_ms);
        if (0.0..=graph_w).contains(&in_x) {
            overlay = overlay.stroke(
                vec![[in_x, 0.0], [in_x, TRACKS_H]],
                1.0,
                c(AMBER).alpha(0.75),
            );
        }
    }
    let head = x(s.snapshot.transport.position_ms);
    if (0.0..=graph_w).contains(&head) {
        let cyan = c(CYAN);
        overlay = overlay
            .stroke(vec![[head, 0.0], [head, TRACKS_H]], 1.0, cyan)
            .fill(
                vec![[head - 5.0, 0.0], [head + 5.0, 0.0], [head, 7.0]],
                cyan,
            );
    }
    el().key("timeline-playhead")
        .absolute(GUTTER, TRACKS_TOP)
        .w(graph_w)
        .h(TRACKS_H)
        .shape(overlay)
}

pub(super) fn view(s: &State, width: f32) -> El {
    let duration = s.snapshot.project.duration_ms;
    let start = s.snapshot.timeline.start_ms;
    let end = s.snapshot.timeline.end_ms.max(start + 1);
    let span = (end - start) as f64;
    let graph_w = (width - GUTTER).max(1.0);
    s.thumbnails.observe_graph_width(graph_w);

    let lane_key = LaneKey {
        project_id: &s.snapshot.project.id,
        source_revision: s.snapshot.source_revision,
        duration_ms: duration,
        is_demo: s.snapshot.project.is_demo,
        start_ms: start,
        end_ms: end,
        width_bits: width.to_bits(),
    };
    let thumb_key = ThumbKey {
        lane: lane_key,
        thumb_revision: s.thumbnails.visual_revision(),
    };
    let chat_key = ChatKey {
        lane: lane_key,
        chat_delay_ms: s.snapshot.settings.chat_delay_ms,
    };
    let search_key = SearchKey {
        lane: lane_key,
        chat_delay_ms: s.snapshot.settings.chat_delay_ms,
        source_filter: s.source_filter,
        query: s.search.text.trim(),
    };

    let topbar_and_ruler_visual = memo("memo-timeline-topbar-ruler", lane_key, || {
        build_topbar_and_ruler_visual(s, start, end, span, graph_w)
    });
    let topbar_and_ruler = col()
        .w_full()
        .h(TOPBAR_H + RULER_H)
        .child(topbar_and_ruler_visual)
        .child(
            seek_surface(
                s,
                "timeline-ruler",
                "Timeline ruler seek position",
                graph_w,
                RULER_H,
            )
            .absolute(GUTTER, TOPBAR_H),
        );

    let markers_base = memo("memo-timeline-markers-base", width.to_bits(), || {
        build_markers_lane_base(graph_w)
    });
    let markers_overlay = memo(
        "memo-timeline-markers-items",
        (lane_key, s.snapshot.project_revision),
        || build_markers_overlay(s, duration, start, end, span, graph_w),
    );
    let markers_lane = col()
        .w_full()
        .h(MARKERS_H)
        .child(markers_base)
        .child(
            seek_surface(
                s,
                "timeline-markers",
                "Timeline markers seek position",
                graph_w,
                MARKERS_H,
            )
            .absolute(GUTTER, 0.0),
        )
        .child(markers_overlay.absolute(GUTTER, 0.0));

    let thumbnails_visual = memo("memo-timeline-thumbnails", thumb_key, || {
        build_thumbnails_lane_visual(s, start, end, graph_w)
    });
    let mut thumbnails_lane = col().w_full().h(THUMBS_H).child(thumbnails_visual).child(
        seek_surface(
            s,
            "timeline-thumbnails",
            "Timeline video preview seek position",
            graph_w,
            THUMBS_H,
        )
        .absolute(GUTTER, 0.0),
    );
    if matches!(
        s.thumbnails.status(),
        thumbnails::StripStatus::Unavailable(_)
    ) {
        let retry_x = GUTTER + (graph_w - THUMB_RETRY_W - 12.0).max(0.0);
        let retry_y = (THUMBS_H - THUMB_RETRY_H) * 0.5;
        thumbnails_lane = thumbnails_lane.child(
            row()
                .key("timeline-thumbnails-retry")
                .role("button")
                .label("Retry video thumbnails")
                .help("Re-check FFmpeg and media file to load video thumbnails")
                .focusable(true)
                .focus_on_press()
                .absolute(retry_x, retry_y)
                .w(THUMB_RETRY_W)
                .h(THUMB_RETRY_H)
                .center()
                .radius(4.0)
                .fill(c(SURFACE))
                .border(1.0, c(AMBER).alpha(0.6))
                .hover(c(INK).alpha(0.08))
                .press_scale(0.97)
                .on_press(|s: &mut State, tx: &mut Tx| {
                    s.thumbnails.retry(&s.snapshot, s.waker.as_ref());
                    tx.wake_after(std::time::Duration::from_millis(16));
                })
                .child(label("Retry", 10.0, AMBER).truncate()),
        );
    }

    let waveform_visual = memo("memo-timeline-waveform", lane_key, || {
        build_waveform_lane_visual(s, start, end, graph_w)
    });
    let waveform_lane = col().w_full().h(WAVEFORM_H).child(waveform_visual).child(
        seek_surface(
            s,
            "timeline-waveform",
            "Timeline waveform seek position",
            graph_w,
            WAVEFORM_H,
        )
        .absolute(GUTTER, 0.0),
    );

    let audio_events_visual = memo("memo-timeline-audio-events", lane_key, || {
        build_audio_events_lane_visual(s, start, end, graph_w)
    });
    let audio_events_lane = col()
        .w_full()
        .h(AUDIO_EVENTS_H)
        .child(audio_events_visual)
        .child(
            seek_surface(
                s,
                "timeline-audio-events",
                "Timeline audio events seek position",
                graph_w,
                AUDIO_EVENTS_H,
            )
            .absolute(GUTTER, 0.0),
        );

    let chat_visual = memo("memo-timeline-chat-activity", chat_key, || {
        build_chat_activity_visual(s, start, end, span, graph_w)
    });
    let chat_lane = col().w_full().h(CHAT_H).child(chat_visual).child(
        seek_surface(
            s,
            "timeline-chat-activity",
            "Timeline chat activity seek position",
            graph_w,
            CHAT_H,
        )
        .absolute(GUTTER, 0.0),
    );

    let search_visual = memo("memo-timeline-search-visual", search_key, || {
        build_search_hits_visual(s, start, end, graph_w)
    });
    let search_pins = memo("memo-timeline-search-pins", search_key, || {
        build_search_hits_pins(s, start, end, graph_w)
    });
    let search_lane = col()
        .w_full()
        .h(SEARCH_H)
        .child(search_visual)
        .child(
            seek_surface(
                s,
                "timeline-search-hits",
                "Timeline search hits seek position",
                graph_w,
                SEARCH_H,
            )
            .absolute(GUTTER, 0.0),
        )
        .child(search_pins.absolute(GUTTER, 0.0));

    let navigator = memo("memo-timeline-navigator", lane_key, || {
        build_navigator(duration, start, end, graph_w)
    });
    let grid = memo("memo-timeline-grid", width.to_bits(), || {
        build_grid(graph_w)
    });

    col()
        .key("timeline")
        .w_full()
        .h(TIMELINE_HEIGHT)
        .fill(c(BG))
        .border_sides([1.0, 0.0, 0.0, 0.0], c(LINE))
        .child(topbar_and_ruler)
        .child(markers_lane)
        .child(thumbnails_lane)
        .child(waveform_lane)
        .child(audio_events_lane)
        .child(chat_lane)
        .child(search_lane)
        .child(navigator)
        .child(grid)
        .child(playhead_overlay(s, start, end, span, graph_w))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cliptit_core::{Engine, Project};
    use rune::{Env, Runtime};
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        thread,
        time::{Duration, Instant, UNIX_EPOCH},
    };

    fn make_test_state(project: Project) -> State {
        State::from_boot(Boot {
            engine: Engine::new(project),
            server: None,
            settings_path: std::env::temp_dir().join(format!(
                "cliptit-timeline-retry-settings-{}.json",
                std::process::id()
            )),
            startup_error: None,
        })
    }

    fn click_key(rt: &mut Runtime<State>, key: &str) {
        let (x, y) = rt
            .find(key)
            .unwrap_or_else(|| panic!("Missing timeline automation key: {key}"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 30.0);
    }

    #[test]
    fn unavailable_thumbnail_retry_control_restores_ready_frames_without_changing_source() {
        let dir = std::env::temp_dir().join(format!(
            "cliptit-timeline-retry-ui-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("clip.mp4");
        std::fs::write(&file, b"ui-retry-media").unwrap();

        let project = Project {
            id: "ui-retry-proj".into(),
            duration_ms: 60_000,
            media_path: Some(file.to_string_lossy().into_owned()),
            ..Project::default()
        };

        let mut rt = Runtime::new(
            make_test_state(project),
            |s: &State, cx: &mut Cx<State>| view(s, cx.window_size().0),
            (1480.0, TIMELINE_HEIGHT),
            Env::new(true, 1.0),
        );

        let ffmpeg_ready = Arc::new(AtomicBool::new(false));
        let ready_flag = ffmpeg_ready.clone();
        let rgba_bytes =
            vec![160u8; (thumbnails::THUMB_PX_W as usize) * (thumbnails::THUMB_PX_H as usize) * 4];
        let shared_rgba: Arc<[u8]> = Arc::from(rgba_bytes);
        rt.state.thumbnails.set_test_extractor(
            Arc::new(move |_path, _time_ms, _dur, cancelled| {
                if cancelled() {
                    return None;
                }
                if !ready_flag.load(Ordering::Acquire) {
                    return Some(thumbnails::FrameOutcome::MissingFfmpeg);
                }
                Some(thumbnails::FrameOutcome::Frame(shared_rgba.clone()))
            }),
            Duration::ZERO,
        );

        rt.frame(0.0);
        assert!(
            rt.find("timeline-thumbnails-retry").is_none(),
            "retry button must not appear while active"
        );

        // Drive sync until MissingFfmpeg puts the strip into Unavailable.
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let snap = rt.state.snapshot.clone();
            if rt.state.thumbnails.sync(&snap, None) {
                rt.invalidate();
                rt.frame(1.0 / 30.0);
            }
            if matches!(
                rt.state.thumbnails.status(),
                thumbnails::StripStatus::Unavailable(_)
            ) {
                break;
            }
            assert!(Instant::now() < deadline, "expected unavailable state");
            thread::sleep(Duration::from_millis(10));
        }

        assert!(
            rt.find("timeline-thumbnails-retry").is_some(),
            "retry button must appear when thumbnails are unavailable"
        );

        // Simulate FFmpeg becoming installed without changing project or path, then click Retry.
        ffmpeg_ready.store(true, Ordering::Release);
        click_key(&mut rt, "timeline-thumbnails-retry");
        assert_eq!(
            rt.state.thumbnails.status(),
            &thumbnails::StripStatus::Active
        );
        assert!(
            rt.find("timeline-thumbnails-retry").is_none(),
            "retry button should hide once retry transitions strip back to active"
        );

        let deadline = Instant::now() + Duration::from_secs(3);
        while rt.find("timeline-thumb-slot-0").is_none()
            || rt.find("timeline-thumbnails-status").is_some()
        {
            assert!(
                Instant::now() < deadline,
                "thumbnail slots did not render after clicking Retry"
            );
            let snap = rt.state.snapshot.clone();
            if rt.state.thumbnails.sync(&snap, None) {
                rt.invalidate();
                rt.frame(1.0 / 30.0);
            }
            thread::sleep(Duration::from_millis(10));
        }

        assert_eq!(
            rt.state.thumbnails.status(),
            &thumbnails::StripStatus::Active
        );
        assert!(rt.find("timeline-thumbnails-retry").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
