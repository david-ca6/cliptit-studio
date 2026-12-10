use cliptit_core::{ChatBucket, ClassificationBand, Project, WaveformPeak};
use std::collections::HashMap;

pub(crate) fn is_unknown_class(class_name: &str) -> bool {
    let trimmed = class_name.trim();
    trimmed.eq_ignore_ascii_case("unknown")
        || trimmed.to_ascii_lowercase().starts_with("unknown ")
        || trimmed.to_ascii_lowercase().starts_with("unknown(")
}

pub(crate) fn class_color(class_name: &str) -> &'static str {
    if is_unknown_class(class_name) {
        return "#64758b";
    }
    let value = class_name.to_ascii_lowercase();
    if value.contains("laugh") {
        "#eec780"
    } else if value.contains("music") || value.contains("sing") {
        "#a6a2e9"
    } else if value.contains("scream") || value.contains("shout") {
        "#e68f87"
    } else if value.contains("speech") {
        "#6da6a9"
    } else {
        "#7d96b0"
    }
}

/// Select waveform mip level independent of `waveform_levels` input ordering.
/// Picks the coarsest level whose `bucket_ms <= pixel_ms` (max bucket <= pixel resolution),
/// or the finest available resolution when zoomed in past every level.
pub(crate) fn select_waveform_peaks(
    project: &Project,
    span_ms: u64,
    graph_w: f32,
) -> &[WaveformPeak] {
    let pixel_ms = span_ms.max(1) as f64 / graph_w.max(1.0) as f64;
    let non_empty = project
        .waveform_levels
        .iter()
        .filter(|level| !level.peaks.is_empty());

    if let Some(best) = non_empty
        .clone()
        .filter(|level| level.bucket_ms as f64 <= pixel_ms)
        .max_by_key(|level| level.bucket_ms)
    {
        return &best.peaks;
    }

    let finest_level = non_empty.min_by_key(|level| level.bucket_ms);
    if !project.waveform.is_empty() {
        if let Some(level) = finest_level {
            let base_bucket_ms = project
                .waveform
                .first()
                .map(|peak| peak.end_ms.saturating_sub(peak.start_ms))
                .unwrap_or(u64::MAX);
            if level.bucket_ms < base_bucket_ms {
                return &level.peaks;
            }
        }
        return &project.waveform;
    }

    finest_level
        .map(|level| level.peaks.as_slice())
        .unwrap_or(&[])
}

/// Return the slice of validated sorted peaks overlapping half-open `[start_ms, end_ms)`.
pub(crate) fn visible_waveform_slice(
    peaks: &[WaveformPeak],
    start_ms: u64,
    end_ms: u64,
) -> &[WaveformPeak] {
    if peaks.is_empty() || start_ms >= end_ms {
        return &[];
    }
    let first = peaks.partition_point(|peak| peak.end_ms <= start_ms);
    let last = first + peaks[first..].partition_point(|peak| peak.start_ms < end_ms);
    &peaks[first..last]
}

/// Project visible half-open waveform peaks onto per-pixel min/max columns.
pub(crate) fn project_waveform_columns(
    visible_peaks: &[WaveformPeak],
    start_ms: u64,
    end_ms: u64,
    graph_w: f32,
) -> Vec<(f32, f32)> {
    let col_count = graph_w.ceil().max(1.0) as usize;
    let mut columns = vec![(0.0_f32, 0.0_f32); col_count];
    if visible_peaks.is_empty() || start_ms >= end_ms {
        return columns;
    }
    let span = (end_ms - start_ms) as f64;
    let scale = graph_w.max(1.0) as f64 / span;
    for peak in visible_peaks {
        if peak.end_ms <= start_ms || peak.start_ms >= end_ms {
            continue;
        }
        let clipped_start = peak.start_ms.max(start_ms) - start_ms;
        let clipped_end = peak.end_ms.min(end_ms) - start_ms;
        let left = ((clipped_start as f64 * scale).floor() as usize).min(col_count - 1);
        let right = ((clipped_end as f64 * scale).ceil() as usize)
            .max(left + 1)
            .min(col_count);
        for column in &mut columns[left..right] {
            column.0 = column.0.min(peak.min);
            column.1 = column.1.max(peak.max);
        }
    }
    columns
}

/// Return the slice of ordered chat buckets overlapping half-open `[start_ms, end_ms)`.
pub(crate) fn visible_chat_buckets(
    buckets: &[ChatBucket],
    start_ms: u64,
    end_ms: u64,
) -> &[ChatBucket] {
    if buckets.is_empty() || start_ms >= end_ms {
        return &[];
    }
    let first = buckets.partition_point(|bucket| bucket.end_ms <= start_ms);
    let last = first + buckets[first..].partition_point(|bucket| bucket.start_ms < end_ms);
    &buckets[first..last]
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClassRun {
    pub left_px: f32,
    pub width_px: f32,
    pub start_ms: u64,
    pub end_ms: u64,
    pub class_name: String,
    pub color: &'static str,
    pub confidence: f32,
    pub is_unknown: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClassLegendEntry {
    pub class_name: String,
    pub color: &'static str,
    pub max_confidence: f32,
    pub visible_bands: usize,
    pub is_unknown: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct VisibleClasses {
    pub runs: Vec<ClassRun>,
    pub legend: Vec<ClassLegendEntry>,
    pub visible_band_count: usize,
    pub has_unknown: bool,
}

fn beats(
    candidate: &ClassificationBand,
    cand_unknown: bool,
    current: &ClassificationBand,
    curr_unknown: bool,
) -> bool {
    match (cand_unknown, curr_unknown) {
        (false, true) => true,
        (true, false) => false,
        (true, true) => false,
        (false, false) => candidate.confidence > current.confidence,
    }
}

/// Filter classification bands strictly to half-open `[start_ms, end_ms)`, coalesce per pixel
/// column with run-length merging, preserve Unknown spans, and build legend metadata.
pub(crate) fn summarize_visible_classes(
    bands: &[ClassificationBand],
    start_ms: u64,
    end_ms: u64,
    graph_w: f32,
) -> VisibleClasses {
    if bands.is_empty() || start_ms >= end_ms {
        return VisibleClasses::default();
    }
    let col_count = graph_w.ceil().max(1.0) as usize;
    let span = (end_ms - start_ms) as f64;
    let scale = graph_w.max(1.0) as f64 / span;

    let mut cols: Vec<Option<(usize, bool)>> = vec![None; col_count];
    let mut legend_idx: HashMap<&str, usize> = HashMap::new();
    let mut legend: Vec<ClassLegendEntry> = Vec::new();
    let mut visible_band_count = 0usize;
    let mut has_unknown = false;

    for (index, band) in bands.iter().enumerate() {
        if band.end_ms <= start_ms || band.start_ms >= end_ms {
            continue;
        }
        visible_band_count += 1;
        let unknown = is_unknown_class(&band.class_name);
        if unknown {
            has_unknown = true;
        }
        if let Some(&pos) = legend_idx.get(band.class_name.as_str()) {
            let entry = &mut legend[pos];
            entry.visible_bands += 1;
            if band.confidence > entry.max_confidence {
                entry.max_confidence = band.confidence;
            }
        } else {
            let pos = legend.len();
            legend_idx.insert(band.class_name.as_str(), pos);
            legend.push(ClassLegendEntry {
                class_name: band.class_name.clone(),
                color: class_color(&band.class_name),
                max_confidence: band.confidence,
                visible_bands: 1,
                is_unknown: unknown,
            });
        }

        let clipped_start = band.start_ms.max(start_ms) - start_ms;
        let clipped_end = band.end_ms.min(end_ms) - start_ms;
        if clipped_end <= clipped_start {
            continue;
        }
        let left = ((clipped_start as f64 * scale).floor() as usize).min(col_count - 1);
        let right = ((clipped_end as f64 * scale).ceil() as usize)
            .max(left + 1)
            .min(col_count);

        for slot in &mut cols[left..right] {
            match *slot {
                None => *slot = Some((index, unknown)),
                Some((curr_idx, curr_unknown)) => {
                    if beats(band, unknown, &bands[curr_idx], curr_unknown) {
                        *slot = Some((index, unknown));
                    }
                }
            }
        }
    }

    let mut runs: Vec<ClassRun> = Vec::new();
    let mut col = 0;
    while col < col_count {
        let Some((idx, unknown)) = cols[col] else {
            col += 1;
            continue;
        };
        let band = &bands[idx];
        let color = class_color(&band.class_name);
        let run_start_col = col;
        let mut min_start = band.start_ms;
        let mut max_end = band.end_ms;
        let mut max_conf = band.confidence;
        col += 1;
        while col < col_count {
            let Some((next_idx, next_unknown)) = cols[col] else {
                break;
            };
            let next_band = &bands[next_idx];
            if next_unknown == unknown && next_band.class_name == band.class_name {
                min_start = min_start.min(next_band.start_ms);
                max_end = max_end.max(next_band.end_ms);
                if next_band.confidence > max_conf {
                    max_conf = next_band.confidence;
                }
                col += 1;
            } else {
                break;
            }
        }
        let left_px = run_start_col as f32;
        let right_px = (col as f32).min(graph_w);
        if right_px > left_px {
            runs.push(ClassRun {
                left_px,
                width_px: right_px - left_px,
                start_ms: min_start,
                end_ms: max_end,
                class_name: band.class_name.clone(),
                color,
                confidence: max_conf,
                is_unknown: unknown,
            });
        }
    }

    legend.sort_by(|a, b| {
        a.is_unknown
            .cmp(&b.is_unknown)
            .then_with(|| b.max_confidence.total_cmp(&a.max_confidence))
            .then_with(|| b.visible_bands.cmp(&a.visible_bands))
            .then_with(|| a.class_name.cmp(&b.class_name))
    });

    VisibleClasses {
        runs,
        legend,
        visible_band_count,
        has_unknown,
    }
}

pub(crate) fn format_class_legend_short(classes: &VisibleClasses) -> String {
    if classes.legend.is_empty() {
        return "No classes in view".into();
    }
    let mut parts: Vec<String> = Vec::new();
    let mut included_unknown = false;
    for entry in classes.legend.iter().take(2) {
        if entry.is_unknown {
            included_unknown = true;
            parts.push(entry.class_name.clone());
        } else {
            parts.push(format!(
                "{} {:.0}%",
                entry.class_name,
                entry.max_confidence * 100.0
            ));
        }
    }
    if classes.has_unknown && !included_unknown {
        parts.push("Unknown".into());
    } else if classes.legend.len() > 2 {
        parts.push(format!("+{}", classes.legend.len() - 2));
    }
    parts.join(", ")
}

pub(crate) fn format_class_legend_hover(classes: &VisibleClasses) -> String {
    if classes.legend.is_empty() {
        return "No audio classification bands in the current viewport.".into();
    }
    let mut parts: Vec<String> = Vec::new();
    for entry in classes.legend.iter().take(10) {
        if entry.is_unknown {
            parts.push(format!(
                "{} ({} bands, below threshold)",
                entry.class_name, entry.visible_bands
            ));
        } else {
            parts.push(format!(
                "{} {:.0}% ({} bands)",
                entry.class_name,
                entry.max_confidence * 100.0,
                entry.visible_bands
            ));
        }
    }
    if classes.legend.len() > 10 {
        parts.push(format!("+{} more classes", classes.legend.len() - 10));
    }
    format!(
        "Visible audio classes ({} bands): {}",
        classes.visible_band_count,
        parts.join("; ")
    )
}

#[cfg(test)]
mod tests {
    use super::super::super::*;
    use super::super::{CHAT_BUILDS, HEADER_BUILDS, WAVEFORM_BUILDS};
    use super::{
        format_class_legend_hover, format_class_legend_short, project_waveform_columns,
        select_waveform_peaks, summarize_visible_classes, visible_chat_buckets,
        visible_waveform_slice,
    };
    use cliptit_core::{
        ChatBucket, ChatMessage, ClassificationBand, Engine, Marker, Project, Provenance,
        TranscriptSpan, WaveformLevel, WaveformPeak, Word, chat_buckets,
    };
    use rune::{Env, Runtime, thread_cpu_mark, thread_cpu_since};
    use std::time::Instant;

    fn reset_build_counters() {
        HEADER_BUILDS.with(|c| c.set(0));
        WAVEFORM_BUILDS.with(|c| c.set(0));
        CHAT_BUILDS.with(|c| c.set(0));
    }

    fn build_counters() -> (usize, usize, usize) {
        (
            HEADER_BUILDS.with(|c| c.get()),
            WAVEFORM_BUILDS.with(|c| c.get()),
            CHAT_BUILDS.with(|c| c.get()),
        )
    }

    fn timeline_runtime(project: Project, width: f32) -> Runtime<State> {
        let mut rt = Runtime::new(
            make_state(project),
            |s: &State, cx: &mut Cx<State>| super::super::view(s, cx.window_size().0),
            (width, 310.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt
    }

    fn slider_a11y_values(rt: &Runtime<State>) -> Vec<f64> {
        let tree = rt.accessibility_tree();
        tree.nodes
            .iter()
            .filter_map(|(_, node)| {
                if node.role() == rune::accesskit::Role::Slider {
                    node.numeric_value()
                } else {
                    None
                }
            })
            .collect()
    }

    fn click_key(rt: &mut Runtime<State>, key: &str) {
        let (x, y) = rt
            .find(key)
            .unwrap_or_else(|| panic!("Missing timeline automation key: {key}"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 30.0);
    }

    fn assert_matches_fresh_timeline(rt: &mut Runtime<State>, width: f32, step: &str) {
        rt.settle_all();
        rt.frame(1.0 / 30.0);
        let saved = build_counters();
        let snap = rt.state.snapshot.clone();
        let engine = Engine::new(snap.project.clone());
        let mut fresh_state = State::from_boot(Boot {
            engine,
            server: None,
            settings_path: std::env::temp_dir().join(format!(
                "cliptit-timeline-fresh-{}.json",
                std::process::id()
            )),
            startup_error: None,
        });
        fresh_state.snapshot = snap;
        let mut fresh = Runtime::new(
            fresh_state,
            |s: &State, cx: &mut Cx<State>| super::super::view(s, cx.window_size().0),
            (width, 310.0),
            Env::new(true, 1.0),
        );
        fresh.frame(0.0);
        HEADER_BUILDS.with(|c| c.set(saved.0));
        WAVEFORM_BUILDS.with(|c| c.set(saved.1));
        CHAT_BUILDS.with(|c| c.set(saved.2));

        assert_eq!(
            rt.instances().len(),
            fresh.instances().len(),
            "step={step}: cached timeline GPU instance count must match fresh uncached render"
        );
        let cached_legend = rt
            .elements()
            .into_iter()
            .find(|el| el.key.as_deref() == Some("waveform-class-legend"))
            .expect("cached legend missing");
        let fresh_legend = fresh
            .elements()
            .into_iter()
            .find(|el| el.key.as_deref() == Some("waveform-class-legend"))
            .expect("fresh legend missing");
        assert_eq!(cached_legend.text, fresh_legend.text);
        assert_eq!(cached_legend.help, fresh_legend.help);
        assert_eq!(slider_a11y_values(rt), slider_a11y_values(&fresh));
    }

    #[test]
    fn half_open_boundaries_exclude_adjacent_peaks_chat_and_classes() {
        let peaks = vec![
            WaveformPeak {
                start_ms: 9_500,
                end_ms: 10_000,
                min: -1.0,
                max: 1.0,
                rms: 0.9,
            },
            WaveformPeak {
                start_ms: 14_000,
                end_ms: 15_000,
                min: -0.25,
                max: 0.25,
                rms: 0.2,
            },
            WaveformPeak {
                start_ms: 20_000,
                end_ms: 20_500,
                min: -1.0,
                max: 1.0,
                rms: 0.9,
            },
        ];
        let visible = visible_waveform_slice(&peaks, 10_000, 20_000);
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].start_ms, 14_000);

        let columns = project_waveform_columns(&peaks, 10_000, 20_000, 100.0);
        assert_eq!(
            columns[0],
            (0.0, 0.0),
            "peak ending at start_ms must not smear into col 0"
        );
        assert_eq!(
            columns[99],
            (0.0, 0.0),
            "peak starting at end_ms must not smear into last col"
        );
        assert_eq!(columns[40], (-0.25, 0.25));

        let buckets = vec![
            ChatBucket {
                start_ms: 0,
                end_ms: 10_000,
                message_count: 999,
                unique_authors: 500,
            },
            ChatBucket {
                start_ms: 10_000,
                end_ms: 15_000,
                message_count: 4,
                unique_authors: 3,
            },
            ChatBucket {
                start_ms: 20_000,
                end_ms: 25_000,
                message_count: 888,
                unique_authors: 400,
            },
        ];
        let vis_chat = visible_chat_buckets(&buckets, 10_000, 20_000);
        assert_eq!(vis_chat.len(), 1);
        assert_eq!(vis_chat[0].message_count, 4);

        let bands = vec![
            ClassificationBand {
                id: "before".into(),
                start_ms: 0,
                end_ms: 10_000,
                class_name: "Scream".into(),
                confidence: 0.99,
                class_id: Some(1),
            },
            ClassificationBand {
                id: "inside".into(),
                start_ms: 12_000,
                end_ms: 16_000,
                class_name: "Laughter".into(),
                confidence: 0.85,
                class_id: Some(2),
            },
            ClassificationBand {
                id: "after".into(),
                start_ms: 20_000,
                end_ms: 25_000,
                class_name: "Music".into(),
                confidence: 0.95,
                class_id: Some(3),
            },
        ];
        let vis_cls = summarize_visible_classes(&bands, 10_000, 20_000, 100.0);
        assert_eq!(vis_cls.visible_band_count, 1);
        assert_eq!(vis_cls.runs.len(), 1);
        assert_eq!(vis_cls.runs[0].class_name, "Laughter");
        assert_eq!(vis_cls.legend.len(), 1);
        assert_eq!(vis_cls.legend[0].class_name, "Laughter");
    }

    #[test]
    fn waveform_mip_selection_is_order_independent_and_uses_finest_fallback() {
        let make_level = |bucket_ms: u64, marker: f32| WaveformLevel {
            bucket_ms,
            peaks: vec![WaveformPeak {
                start_ms: 0,
                end_ms: bucket_ms,
                min: -marker,
                max: marker,
                rms: marker * 0.5,
            }],
        };

        let orders = [
            vec![
                make_level(100, 0.1),
                make_level(1_000, 0.5),
                make_level(10_000, 0.9),
            ],
            vec![
                make_level(10_000, 0.9),
                make_level(1_000, 0.5),
                make_level(100, 0.1),
            ],
            vec![
                make_level(1_000, 0.5),
                make_level(10_000, 0.9),
                make_level(100, 0.1),
            ],
        ];

        for levels in &orders {
            let project = Project {
                duration_ms: 10_000_000,
                waveform_levels: levels.clone(),
                ..Project::default()
            };
            // pixel_ms = 2_500 -> max bucket <= 2_500 is 1_000 (marker 0.5)
            assert_eq!(
                select_waveform_peaks(&project, 2_500_000, 1_000.0)[0].max,
                0.5
            );
            // pixel_ms = 10_000 -> max bucket <= 10_000 is 10_000 (marker 0.9)
            assert_eq!(
                select_waveform_peaks(&project, 10_000_000, 1_000.0)[0].max,
                0.9
            );
            // pixel_ms = 25 -> none <= 25, fallback to min bucket 100 (marker 0.1)
            assert_eq!(select_waveform_peaks(&project, 25_000, 1_000.0)[0].max, 0.1);
        }

        // If base waveform is finer (50ms) than all mip levels (100ms, 1000ms), zoomed-in fallback picks base.
        let finer_base = Project {
            duration_ms: 10_000_000,
            waveform: vec![WaveformPeak {
                start_ms: 0,
                end_ms: 50,
                min: -0.33,
                max: 0.33,
                rms: 0.15,
            }],
            waveform_levels: orders[1].clone(),
            ..Project::default()
        };
        assert_eq!(
            select_waveform_peaks(&finer_base, 25_000, 1_000.0)[0].max,
            0.33
        );
    }

    #[test]
    fn classification_paint_limits_to_visible_bands_preserves_unknown_and_exposes_legend() {
        let bands = vec![
            ClassificationBand {
                id: "offscreen".into(),
                start_ms: 0,
                end_ms: 10_000,
                class_name: "Scream".into(),
                confidence: 0.99,
                class_id: Some(1),
            },
            ClassificationBand {
                id: "unk-overlap".into(),
                start_ms: 10_000,
                end_ms: 15_000,
                class_name: "Unknown".into(),
                confidence: 0.0,
                class_id: None,
            },
            ClassificationBand {
                id: "laugh".into(),
                start_ms: 10_000,
                end_ms: 15_000,
                class_name: "Laughter".into(),
                confidence: 0.88,
                class_id: Some(13),
            },
            ClassificationBand {
                id: "unk-sole".into(),
                start_ms: 15_000,
                end_ms: 20_000,
                class_name: "Unknown".into(),
                confidence: 0.0,
                class_id: None,
            },
        ];
        let summary = summarize_visible_classes(&bands, 10_000, 20_000, 100.0);
        assert!(summary.has_unknown);
        assert_eq!(summary.visible_band_count, 3);
        assert_eq!(summary.runs.len(), 2);
        assert_eq!(summary.runs[0].class_name, "Laughter");
        assert!(!summary.runs[0].is_unknown);
        assert_eq!(summary.runs[1].class_name, "Unknown");
        assert!(summary.runs[1].is_unknown);

        let short = format_class_legend_short(&summary);
        let hover = format_class_legend_hover(&summary);
        assert!(short.contains("Laughter 88%"), "short legend: {short}");
        assert!(
            short.contains("Unknown"),
            "short legend must preserve Unknown: {short}"
        );
        assert!(hover.contains("Laughter 88%"), "hover legend: {hover}");
        assert!(
            hover.contains("Unknown"),
            "hover legend must preserve Unknown: {hover}"
        );
        assert!(
            !hover.contains("Scream"),
            "offscreen class must not appear: {hover}"
        );

        // Bounded runs on 4h VOD with 33,000 bands.
        let project = synthetic_4h_demo_project();
        let wide =
            summarize_visible_classes(&project.classifications, 0, project.duration_ms, 1320.0);
        assert!(
            wide.runs.len() <= 1320,
            "coalesced runs must be bounded by pixel columns: {}",
            wide.runs.len()
        );
        assert!(wide.has_unknown);

        let rt = timeline_runtime(project, 1480.0);
        let legend_el = rt
            .elements()
            .into_iter()
            .find(|el| el.key.as_deref() == Some("waveform-class-legend"))
            .expect("waveform-class-legend must be rendered");
        let help = legend_el.help.as_deref().unwrap_or("");
        assert!(help.contains("Unknown"));
        assert!(help.contains('%'));
    }

    #[test]
    fn warm_playback_caches_lanes_while_updating_playhead_and_slider_a11y() {
        let project = Engine::demo().snapshot().project;
        reset_build_counters();
        let mut rt = timeline_runtime(project, 1480.0);
        assert_eq!(build_counters(), (1, 1, 1));

        for step in 1..=10u64 {
            let pos = step * 33;
            rt.state
                .engine
                .execute_json(json!({"command": "sync_position", "position_ms": pos}))
                .unwrap();
            rt.state.refresh();
            rt.invalidate();
            rt.frame(1.0 / 30.0);

            assert_eq!(
                build_counters(),
                (1, 1, 1),
                "warm playhead ticks must not rebuild stable timeline lanes"
            );
            let values = slider_a11y_values(&rt);
            assert_eq!(
                values.len(),
                3,
                "waveform, activity, engagement sliders must exist"
            );
            for v in values {
                assert_eq!(
                    v, pos as f64,
                    "slider a11y range_value must update per frame"
                );
            }
        }
    }

    #[test]
    fn timeline_invalidates_and_matches_fresh_render_after_data_offset_viewport_and_project_changes()
     {
        let mut project_a = Engine::demo().snapshot().project;
        reset_build_counters();
        let mut rt = timeline_runtime(project_a.clone(), 1480.0);
        assert_eq!(build_counters(), (1, 1, 1));
        assert_matches_fresh_timeline(&mut rt, 1480.0, "initial");

        // 1. Chat delay offset change invalidates chat lanes ONLY (waveform/header stay cached).
        rt.state
            .dispatch(json!({"command": "set_chat_delay", "delay_ms": 15_000}));
        assert!(
            rt.state.error.is_none(),
            "unexpected error: {:?}",
            rt.state.error
        );
        assert_eq!(rt.state.snapshot.settings.chat_delay_ms, 15_000);
        rt.invalidate();
        rt.frame(1.0 / 30.0);
        assert_eq!(build_counters(), (1, 1, 2));
        // Confirm canonical chat_buckets changes when chat_delay_ms shifts.
        let shifted = chat_buckets(&rt.state.snapshot.project, 4_500, 15_000).unwrap();
        let unshifted = chat_buckets(&rt.state.snapshot.project, 4_500, 0).unwrap();
        assert_ne!(shifted, unshifted);
        assert_matches_fresh_timeline(&mut rt, 1480.0, "chat_delay");

        // 2. Data change (add marker bumps project_revision) invalidates all lanes.
        rt.state.dispatch(json!({
            "command": "add_marker",
            "start_ms": 50_000,
            "end_ms": 70_000,
            "label": "New moment"
        }));
        assert!(
            rt.state.error.is_none(),
            "unexpected error: {:?}",
            rt.state.error
        );
        rt.invalidate();
        rt.frame(1.0 / 30.0);
        assert_eq!(build_counters(), (2, 2, 3));
        assert_matches_fresh_timeline(&mut rt, 1480.0, "add_marker");

        // 3. Viewport zoom change invalidates all lanes.
        rt.state
            .dispatch(json!({"command": "set_zoom", "start_ms": 300_000, "end_ms": 400_000}));
        assert!(
            rt.state.error.is_none(),
            "unexpected error: {:?}",
            rt.state.error
        );
        rt.invalidate();
        rt.frame(1.0 / 30.0);
        assert_eq!(build_counters(), (3, 3, 4));
        assert_matches_fresh_timeline(&mut rt, 1480.0, "set_zoom");

        // 4. Width resize invalidates all lanes.
        rt.set_viewport((1120.0, 310.0), 1.0);
        rt.frame(1.0 / 30.0);
        assert_eq!(build_counters(), (4, 4, 5));
        assert_matches_fresh_timeline(&mut rt, 1120.0, "resize");

        // 5. Importing a second distinct project invalidates all lanes and updates class legend.
        project_a.id = "second-project-id".into();
        project_a.classifications = vec![ClassificationBand {
            id: "only-unknown".into(),
            start_ms: 0,
            end_ms: project_a.duration_ms,
            class_name: "Unknown".into(),
            confidence: 0.0,
            class_id: None,
        }];
        rt.state.dispatch(
            json!({"command": "import_project", "project": project_a, "discard_unsaved": true}),
        );
        assert!(
            rt.state.error.is_none(),
            "unexpected error: {:?}",
            rt.state.error
        );
        rt.invalidate();
        rt.frame(1.0 / 30.0);
        assert_eq!(build_counters(), (5, 5, 6));
        assert_matches_fresh_timeline(&mut rt, 1120.0, "import_project");
        let legend = rt
            .elements()
            .into_iter()
            .find(|el| el.key.as_deref() == Some("waveform-class-legend"))
            .unwrap();
        assert!(legend.text.as_deref().unwrap_or("").contains("Unknown"));

        // 6. Multiple independent Runtime scenes stay isolated with zero global cache crosstalk.
        let mut rt_other = timeline_runtime(Engine::demo().snapshot().project, 1480.0);
        rt_other.state.seek(42_000);
        rt_other.invalidate();
        rt_other.frame(1.0 / 30.0);
        assert_matches_fresh_timeline(&mut rt, 1120.0, "multi_scene_rt");
        assert_matches_fresh_timeline(&mut rt_other, 1480.0, "multi_scene_other");
    }

    #[test]
    fn automation_keys_and_shared_core_seek_remain_intact() {
        let mut rt = timeline_runtime(Engine::demo().snapshot().project, 1480.0);
        for key in [
            "timeline",
            "zoom-out",
            "zoom-in",
            "zoom-fit",
            "waveform",
            "activity",
            "engagement",
            "navigator",
            "waveform-class-legend",
        ] {
            assert!(rt.find(key).is_some(), "Expected automation key {key}");
        }

        let duration = rt.state.snapshot.project.duration_ms;
        // Clicking each seek surface seeks the shared Engine playhead to ~midpoint.
        for key in ["waveform", "activity", "engagement"] {
            rt.state.seek(0);
            rt.invalidate();
            rt.frame(1.0 / 30.0);
            click_key(&mut rt, key);
            assert!(
                rt.state
                    .engine
                    .snapshot()
                    .transport
                    .position_ms
                    .abs_diff(duration / 2)
                    < 2_000,
                "clicking {key} must seek shared core playhead"
            );
        }

        // Core API seek reflects in timeline slider a11y values.
        rt.state
            .engine
            .execute_json(json!({"command": "seek", "position_ms": 210_000}))
            .unwrap();
        rt.state.refresh();
        rt.invalidate();
        rt.frame(1.0 / 30.0);
        assert_eq!(slider_a11y_values(&rt), vec![210_000.0; 3]);

        // Zoom controls and navigator drag route through core set_zoom.
        click_key(&mut rt, "zoom-in");
        let zoomed_span = rt.state.snapshot.timeline.end_ms - rt.state.snapshot.timeline.start_ms;
        assert!(zoomed_span < duration);

        // Drag navigator toward the right side of the timeline.
        let (nav_x, nav_y) = rt.find("navigator").unwrap();
        rt.pointer_down(nav_x + 200.0, nav_y);
        rt.pointer_up(nav_x + 200.0, nav_y);
        rt.frame(1.0 / 30.0);
        assert!(rt.state.snapshot.timeline.start_ms > 210_000);

        click_key(&mut rt, "zoom-fit");
        assert_eq!(rt.state.snapshot.timeline.start_ms, 0);
        assert_eq!(rt.state.snapshot.timeline.end_ms, duration);
    }

    /// Build a representative synthetic 4-hour VOD project (14,400,000 ms).
    /// All timestamps, peaks, chat messages, and class scores are synthetic demo data.
    pub(super) fn synthetic_4h_demo_project() -> Project {
        const DURATION_MS: u64 = 4 * 3_600 * 1_000;
        let mut project = Project {
            id: "synthetic-4h-vod-bench-v1".into(),
            title: "4-Hour Stream Benchmark - SYNTHETIC DEMO".into(),
            duration_ms: DURATION_MS,
            is_demo: true,
            audio_sample_rate: Some(16_000),
            transcript_provenance: Some(Provenance {
                model_id: "synthetic-demo-no-model-inference".into(),
                runtime: "synthetic benchmark".into(),
                timestamp_granularity: "synthetic word timestamps".into(),
                ..Provenance::default()
            }),
            classifications_provenance: Some(Provenance {
                model_id: "synthetic-demo-no-model-inference".into(),
                runtime: "synthetic benchmark".into(),
                ..Provenance::default()
            }),
            ..Project::default()
        };

        // 100,000 chat messages across 4h (~6.9 msg/s) from 2,000 distinct authors.
        project.chat.reserve(100_000);
        let texts = [
            "great timing",
            "LOOOL",
            "clip that",
            "let's go",
            "nice play",
            "no way",
        ];
        for i in 0..100_000u64 {
            let time_ms = (i * (DURATION_MS - 1)) / 100_000;
            let author_idx = (i * 37 + (i / 100) * 13) % 2_000;
            project.chat.push(ChatMessage {
                id: format!("bench-chat-{i}"),
                author: format!("user-{author_idx}"),
                author_id: Some(format!("uid-{author_idx}")),
                author_name: Some(format!("Viewer{author_idx}")),
                text: texts[(i as usize) % texts.len()].into(),
                time_ms,
            });
        }

        // 144,000 base waveform peaks (100 ms buckets) + 10x mip pyramid matching helper.
        let mut base_peaks = Vec::with_capacity(144_000);
        for i in 0..144_000u64 {
            let start_ms = i * 100;
            let amp = (0.12 + ((i as f64 * 0.13).sin().abs() * 0.65)) as f32;
            base_peaks.push(WaveformPeak {
                start_ms,
                end_ms: start_ms + 100,
                min: -amp * 0.9,
                max: amp,
                rms: amp * 0.45,
            });
        }
        let coarsen = |src: &[WaveformPeak]| -> Vec<WaveformPeak> {
            src.chunks(10)
                .map(|chunk| {
                    let mut min = 0.0_f32;
                    let mut max = 0.0_f32;
                    let mut rms_sq = 0.0_f32;
                    for p in chunk {
                        min = min.min(p.min);
                        max = max.max(p.max);
                        rms_sq += p.rms * p.rms;
                    }
                    WaveformPeak {
                        start_ms: chunk.first().unwrap().start_ms,
                        end_ms: chunk.last().unwrap().end_ms,
                        min,
                        max,
                        rms: (rms_sq / chunk.len() as f32).sqrt().min(1.0),
                    }
                })
                .collect()
        };
        let level_1000 = coarsen(&base_peaks);
        let level_10000 = coarsen(&level_1000);
        let level_100000 = coarsen(&level_10000);
        project.waveform = base_peaks.clone();
        project.waveform_levels = vec![
            WaveformLevel {
                bucket_ms: 100,
                peaks: base_peaks,
            },
            WaveformLevel {
                bucket_ms: 1_000,
                peaks: level_1000,
            },
            WaveformLevel {
                bucket_ms: 10_000,
                peaks: level_10000,
            },
            WaveformLevel {
                bucket_ms: 100_000,
                peaks: level_100000,
            },
        ];

        // 30,000 YAMNet-like 480ms hops (960ms patch, 480ms stride) with Speech/Music/Laughter/Unknown.
        project.classifications.reserve(36_000);
        let hop_count = (DURATION_MS / 480) as usize;
        for i in 0..hop_count {
            let start_ms = i as u64 * 480;
            let end_ms = (start_ms + 960).min(DURATION_MS);
            if end_ms <= start_ms {
                break;
            }
            match i % 10 {
                0..=3 => {
                    project.classifications.push(ClassificationBand {
                        id: format!("bench-cls-{i}-speech"),
                        start_ms,
                        end_ms,
                        class_name: "Speech (demo)".into(),
                        confidence: 0.72 + (i % 5) as f32 * 0.05,
                        class_id: Some(0),
                    });
                }
                4 => {
                    project.classifications.push(ClassificationBand {
                        id: format!("bench-cls-{i}-laugh"),
                        start_ms,
                        end_ms,
                        class_name: "Laughter (demo)".into(),
                        confidence: 0.86,
                        class_id: Some(13),
                    });
                    project.classifications.push(ClassificationBand {
                        id: format!("bench-cls-{i}-speech-ov"),
                        start_ms,
                        end_ms,
                        class_name: "Speech (demo)".into(),
                        confidence: 0.58,
                        class_id: Some(0),
                    });
                }
                5 | 6 => {
                    project.classifications.push(ClassificationBand {
                        id: format!("bench-cls-{i}-music"),
                        start_ms,
                        end_ms,
                        class_name: "Music (demo)".into(),
                        confidence: 0.64,
                        class_id: Some(132),
                    });
                }
                _ => {
                    project.classifications.push(ClassificationBand {
                        id: format!("bench-cls-{i}-unknown"),
                        start_ms,
                        end_ms,
                        class_name: "Unknown".into(),
                        confidence: 0.0,
                        class_id: None,
                    });
                }
            }
        }

        // 60 markers + 480 transcript spans (1 per 30s chunk).
        for i in 0..60u64 {
            let start_ms = i * 240_000 + 15_000;
            project.markers.push(Marker {
                id: format!("bench-marker-{i}"),
                start_ms,
                end_ms: (start_ms + 25_000).min(DURATION_MS),
                label: format!("Candidate #{i}"),
            });
        }
        for i in 0..480u64 {
            let start_ms = i * 30_000 + 1_000;
            let end_ms = (start_ms + 2_000).min(DURATION_MS);
            project.transcript.push(TranscriptSpan {
                id: format!("bench-span-{i}"),
                start_ms,
                end_ms,
                text: "Synthetic transcript phrase".into(),
                words: vec![
                    Word {
                        text: "Synthetic".into(),
                        start_ms,
                        end_ms: start_ms + 600,
                    },
                    Word {
                        text: "transcript".into(),
                        start_ms: start_ms + 650,
                        end_ms: start_ms + 1_300,
                    },
                    Word {
                        text: "phrase".into(),
                        start_ms: start_ms + 1_350,
                        end_ms,
                    },
                ],
            });
        }

        project
    }

    fn make_state(project: Project) -> State {
        State::from_boot(Boot {
            engine: Engine::new(project),
            server: None,
            settings_path: std::env::temp_dir()
                .join(format!("cliptit-timeline-perf-{}.json", std::process::id())),
            startup_error: None,
        })
    }

    fn measure_warm_frames(label: &str, rt: &mut Runtime<State>, start_pos_ms: u64, frames: usize) {
        // One cold frame at current viewport.
        rt.state
            .engine
            .execute_json(json!({"command": "seek", "position_ms": start_pos_ms}))
            .unwrap();
        rt.state.refresh();
        rt.invalidate();
        let cold_wall_start = Instant::now();
        let cold_cpu_start = thread_cpu_mark();
        rt.frame(1.0 / 30.0);
        let cold_cpu_ms = cold_cpu_start.and_then(thread_cpu_since).unwrap_or(0.0) / 1_000_000.0;
        let cold_wall_ms = cold_wall_start.elapsed().as_secs_f64() * 1_000.0;

        // Warm 30fps playhead frames (only transport.position_ms advances by 33ms/frame).
        let mut cpu_samples_ms = Vec::with_capacity(frames);
        let mut wall_samples_ms = Vec::with_capacity(frames);
        let total_wall_start = Instant::now();
        let total_cpu_start = thread_cpu_mark();
        for step in 1..=frames {
            let next_pos = start_pos_ms + step as u64 * 33;
            rt.state
                .engine
                .execute_json(json!({"command": "sync_position", "position_ms": next_pos}))
                .unwrap();
            rt.state.refresh();
            rt.invalidate();
            let f_wall = Instant::now();
            let f_cpu = thread_cpu_mark();
            rt.frame(1.0 / 30.0);
            let f_cpu_ms = f_cpu.and_then(thread_cpu_since).unwrap_or(0.0) / 1_000_000.0;
            cpu_samples_ms.push(f_cpu_ms);
            wall_samples_ms.push(f_wall.elapsed().as_secs_f64() * 1_000.0);
        }
        let total_cpu_ms = total_cpu_start.and_then(thread_cpu_since).unwrap_or(0.0) / 1_000_000.0;
        let total_wall_ms = total_wall_start.elapsed().as_secs_f64() * 1_000.0;
        cpu_samples_ms.sort_by(f64::total_cmp);
        wall_samples_ms.sort_by(f64::total_cmp);
        let median_cpu = cpu_samples_ms[cpu_samples_ms.len() / 2];
        let p95_cpu = cpu_samples_ms[(cpu_samples_ms.len() * 95) / 100];
        let median_wall = wall_samples_ms[wall_samples_ms.len() / 2];
        let mean_cpu = total_cpu_ms / frames as f64;
        let mean_wall = total_wall_ms / frames as f64;
        let instances = rt.instances().len();
        eprintln!(
            "[BENCH] {label}: cold_cpu={cold_cpu_ms:.3}ms cold_wall={cold_wall_ms:.3}ms | warm({frames}f) mean_cpu={mean_cpu:.3}ms median_cpu={median_cpu:.3}ms p95_cpu={p95_cpu:.3}ms mean_wall={mean_wall:.3}ms median_wall={median_wall:.3}ms | instances={instances}"
        );
    }

    #[test]
    #[ignore = "run explicitly with --ignored --nocapture for 4h VOD benchmark measurements"]
    fn benchmark_4h_timeline_warm_frames() {
        let project = synthetic_4h_demo_project();
        eprintln!(
            "[BENCH] dataset: duration={}ms chat={} waveform={} levels={} classifications={} markers={} profile={}",
            project.duration_ms,
            project.chat.len(),
            project.waveform.len(),
            project.waveform_levels.len(),
            project.classifications.len(),
            project.markers.len(),
            if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            }
        );

        // 1. Timeline-only Runtime: full 4h view & 30s zoomed view.
        {
            let mut rt = Runtime::new(
                make_state(project.clone()),
                |s: &State, cx: &mut Cx<State>| super::super::view(s, cx.window_size().0),
                (1480.0, 310.0),
                Env::new(true, 1.0),
            );
            measure_warm_frames("timeline_only_full_4h", &mut rt, 100_000, 30);

            rt.state
                .engine
                .execute_json(
                    json!({"command": "set_zoom", "start_ms": 7_200_000, "end_ms": 7_230_000}),
                )
                .unwrap();
            rt.state.refresh();
            measure_warm_frames("timeline_only_zoom_30s", &mut rt, 7_205_000, 30);
        }

        // 2. Full Studio app view Runtime: full 4h view & 30s zoomed view.
        {
            let mut rt = Runtime::new(
                make_state(project),
                super::super::super::view,
                (1480.0, 940.0),
                Env::new(true, 1.0),
            );
            measure_warm_frames("full_app_full_4h", &mut rt, 100_000, 30);

            rt.state
                .engine
                .execute_json(
                    json!({"command": "set_zoom", "start_ms": 7_200_000, "end_ms": 7_230_000}),
                )
                .unwrap();
            rt.state.refresh();
            measure_warm_frames("full_app_zoom_30s", &mut rt, 7_205_000, 30);
        }
    }
}
