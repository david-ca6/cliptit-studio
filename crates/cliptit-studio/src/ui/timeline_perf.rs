use cliptit_core::{
    ChatAnalyticsIndex, ChatBucket, ClassificationBand, CoreError, Project, SearchSource, Snapshot,
    TranscriptSpan, WaveformPeak, adjusted_chat_time,
};
use std::collections::HashMap;

const CLASS_BLOCK_SIZE: usize = 64;
const SEARCH_CLUSTER_MIN_PX: f32 = 8.0;

pub(crate) fn is_unknown_class(class_name: &str) -> bool {
    let trimmed = class_name.trim();
    if trimmed.eq_ignore_ascii_case("unknown") {
        return true;
    }
    let bytes = trimmed.as_bytes();
    bytes.len() >= 8
        && bytes[..7].eq_ignore_ascii_case(b"unknown")
        && matches!(bytes[7], b' ' | b'(')
}

pub(crate) fn class_color(class_name: &str) -> &'static str {
    if is_unknown_class(class_name) {
        return "#64758b";
    }
    let value = class_name.to_ascii_lowercase();
    if value.contains("laugh") || value.contains("giggle") || value.contains("chuckle") {
        "#eec780"
    } else if value.contains("music") || value.contains("sing") {
        "#a6a2e9"
    } else if value.contains("scream") || value.contains("shout") || value.contains("yell") {
        "#e68f87"
    } else if value.contains("cheer") || value.contains("applause") || value.contains("clap") {
        "#8fd694"
    } else if value.contains("cry") || value.contains("sob") || value.contains("gasp") {
        "#d99ac5"
    } else if value.contains("silence") {
        "#556274"
    } else if value.contains("speech") || value.contains("talk") || value.contains("voice") {
        "#6da6a9"
    } else {
        "#7d96b0"
    }
}

/// Explicit provenance for audio classification bands so UI never confuses synthetic demo
/// scores, imported unattributed data, missing classifications, and real model inference.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum AudioClassProvenance {
    Missing,
    Demo,
    Model { model_id: String, runtime: String },
    ImportedUnattributed,
}

impl AudioClassProvenance {
    pub(crate) fn badge_text(&self) -> String {
        match self {
            Self::Missing => "UNAVAILABLE".into(),
            Self::Demo => "SYNTHETIC DEMO".into(),
            Self::Model { model_id, .. } => {
                let lower = model_id.to_ascii_lowercase();
                if lower.contains("yamnet") {
                    "MODEL / YAMNET".into()
                } else {
                    let short = model_id
                        .rsplit('/')
                        .find(|part| !part.is_empty())
                        .unwrap_or(model_id);
                    format!("MODEL / {}", short.to_ascii_uppercase())
                }
            }
            Self::ImportedUnattributed => "IMPORTED / NO MODEL META".into(),
        }
    }

    pub(crate) fn detail_text(&self) -> String {
        match self {
            Self::Missing => {
                "No audio classifications loaded. Run Audio classes (YAMNet) to classify source audio."
                    .into()
            }
            Self::Demo => {
                "Synthetic demo audio classes (built-in demo data; no model inference was run)."
                    .into()
            }
            Self::Model { model_id, runtime } => {
                if runtime.trim().is_empty() {
                    format!("Model inference: {model_id}.")
                } else {
                    format!("Model inference: {model_id} ({runtime}).")
                }
            }
            Self::ImportedUnattributed => {
                "Imported audio classification bands without model provenance metadata.".into()
            }
        }
    }
}

pub(crate) fn audio_class_provenance(project: &Project) -> AudioClassProvenance {
    if project.classifications.is_empty() {
        return AudioClassProvenance::Missing;
    }
    let provenance_is_synthetic = project
        .classifications_provenance
        .as_ref()
        .is_some_and(|prov| {
            let model = prov.model_id.to_ascii_lowercase();
            let runtime = prov.runtime.to_ascii_lowercase();
            model.contains("demo")
                || model.contains("synthetic")
                || runtime.contains("demo")
                || runtime.contains("synthetic")
        });
    if project.is_demo || provenance_is_synthetic {
        return AudioClassProvenance::Demo;
    }
    if let Some(prov) = &project.classifications_provenance
        && !prov.model_id.trim().is_empty()
    {
        return AudioClassProvenance::Model {
            model_id: prov.model_id.clone(),
            runtime: prov.runtime.clone(),
        };
    }
    AudioClassProvenance::ImportedUnattributed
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
#[cfg(test)]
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

pub(crate) fn format_class_legend_hover_with_provenance(
    classes: &VisibleClasses,
    provenance: &AudioClassProvenance,
) -> String {
    let summary = format_class_legend_hover(classes);
    format!("{} {}", provenance.detail_text(), summary)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TimelineSearchHit {
    pub id: String,
    pub source: SearchSource,
    pub time_ms: u64,
    pub text: String,
    pub author: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SearchHitColumn {
    pub x_px: usize,
    pub transcript_count: usize,
    pub chat_count: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SearchHitCluster {
    pub id: String,
    pub center_px: f32,
    pub seek_ms: u64,
    pub count: usize,
    pub has_transcript: bool,
    pub has_chat: bool,
    pub preview_text: String,
    pub author: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct VisibleSearchHits {
    pub active: bool,
    pub total_hits: usize,
    pub visible_hits: usize,
    pub columns: Vec<SearchHitColumn>,
    pub clusters: Vec<SearchHitCluster>,
}

pub(crate) fn parse_search_source(filter: &str) -> SearchSource {
    match filter {
        "chat" => SearchSource::Chat,
        "transcript" => SearchSource::Transcript,
        _ => SearchSource::All,
    }
}

/// Mirror `cliptit_core::engine::matching_word` so timeline search hits land on the exact
/// same word start timestamp as the core `Command::Search` results.
fn matching_word_index(span: &TranscriptSpan, indexed: &str, match_offset: usize) -> Option<usize> {
    let mut cursor = 0;
    for (index, word) in span.words.iter().enumerate() {
        let text = word.text.to_lowercase();
        if text.is_empty() {
            continue;
        }
        let start = cursor + indexed[cursor..].find(&text)?;
        let end = start + text.len();
        if match_offset < end {
            return Some(index);
        }
        cursor = end;
    }
    None
}

/// Collect all search hits across the entire project (not truncated to a source-list page),
/// matching core `Command::Search` chat delay and transcript word timestamp semantics.
pub(crate) fn collect_search_hits(
    project: &Project,
    chat_delay_ms: i64,
    query: &str,
    source_filter: &str,
    chat_lower: Option<&[String]>,
    transcript_lower: Option<&[String]>,
) -> Vec<TimelineSearchHit> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() || needle.len() > 4_096 {
        return Vec::new();
    }
    let source = parse_search_source(source_filter);
    let mut hits = Vec::new();

    if matches!(source, SearchSource::All | SearchSource::Chat) {
        if let Some(indexed_chat) = chat_lower
            && indexed_chat.len() == project.chat.len()
        {
            for (message, indexed) in project.chat.iter().zip(indexed_chat) {
                if indexed.contains(&needle) {
                    let time_ms =
                        adjusted_chat_time(message.time_ms, chat_delay_ms, project.duration_ms);
                    hits.push(TimelineSearchHit {
                        id: message.id.clone(),
                        source: SearchSource::Chat,
                        time_ms,
                        text: message.text.clone(),
                        author: Some(
                            message
                                .author_name
                                .as_deref()
                                .unwrap_or(&message.author)
                                .to_string(),
                        ),
                    });
                }
            }
        } else {
            for message in &project.chat {
                if message.text.to_lowercase().contains(&needle) {
                    let time_ms =
                        adjusted_chat_time(message.time_ms, chat_delay_ms, project.duration_ms);
                    hits.push(TimelineSearchHit {
                        id: message.id.clone(),
                        source: SearchSource::Chat,
                        time_ms,
                        text: message.text.clone(),
                        author: Some(
                            message
                                .author_name
                                .as_deref()
                                .unwrap_or(&message.author)
                                .to_string(),
                        ),
                    });
                }
            }
        }
    }

    if matches!(source, SearchSource::All | SearchSource::Transcript) {
        if let Some(indexed_transcript) = transcript_lower
            && indexed_transcript.len() == project.transcript.len()
        {
            for (span, indexed) in project.transcript.iter().zip(indexed_transcript) {
                if let Some(match_offset) = indexed.find(&needle) {
                    let word_index = matching_word_index(span, indexed, match_offset);
                    let time_ms =
                        word_index.map_or(span.start_ms, |index| span.words[index].start_ms);
                    hits.push(TimelineSearchHit {
                        id: span.id.clone(),
                        source: SearchSource::Transcript,
                        time_ms,
                        text: span.text.clone(),
                        author: None,
                    });
                }
            }
        } else {
            for span in &project.transcript {
                let indexed = span.text.to_lowercase();
                if let Some(match_offset) = indexed.find(&needle) {
                    let word_index = matching_word_index(span, &indexed, match_offset);
                    let time_ms =
                        word_index.map_or(span.start_ms, |index| span.words[index].start_ms);
                    hits.push(TimelineSearchHit {
                        id: span.id.clone(),
                        source: SearchSource::Transcript,
                        time_ms,
                        text: span.text.clone(),
                        author: None,
                    });
                }
            }
        }
    }

    hits.sort_by(|left, right| {
        left.time_ms
            .cmp(&right.time_ms)
            .then_with(|| left.id.cmp(&right.id))
    });
    hits
}

/// Project sorted search hits onto pixel-bounded tick columns and clickable hit clusters
/// for half-open `[start_ms, end_ms)`.
pub(crate) fn summarize_visible_search_hits(
    all_hits: &[TimelineSearchHit],
    active: bool,
    start_ms: u64,
    end_ms: u64,
    graph_w: f32,
) -> VisibleSearchHits {
    if !active {
        return VisibleSearchHits::default();
    }
    let total_hits = all_hits.len();
    if all_hits.is_empty() || start_ms >= end_ms || graph_w <= 0.0 {
        return VisibleSearchHits {
            active: true,
            total_hits,
            visible_hits: 0,
            columns: Vec::new(),
            clusters: Vec::new(),
        };
    }

    let first = all_hits.partition_point(|hit| hit.time_ms < start_ms);
    let last = first + all_hits[first..].partition_point(|hit| hit.time_ms < end_ms);
    let visible = &all_hits[first..last];
    if visible.is_empty() {
        return VisibleSearchHits {
            active: true,
            total_hits,
            visible_hits: 0,
            columns: Vec::new(),
            clusters: Vec::new(),
        };
    }

    let col_count = graph_w.ceil().max(1.0) as usize;
    let span = (end_ms - start_ms) as f64;
    let scale = graph_w.max(1.0) as f64 / span;

    let mut columns: Vec<SearchHitColumn> = Vec::new();
    let mut clusters: Vec<SearchHitCluster> = Vec::new();

    for hit in visible {
        let px_f = ((hit.time_ms - start_ms) as f64 * scale) as f32;
        let x_px = (px_f.floor().max(0.0) as usize).min(col_count - 1);
        let is_transcript = hit.source == SearchSource::Transcript;

        if let Some(last_col) = columns.last_mut()
            && last_col.x_px == x_px
        {
            if is_transcript {
                last_col.transcript_count += 1;
            } else {
                last_col.chat_count += 1;
            }
        } else {
            columns.push(SearchHitColumn {
                x_px,
                transcript_count: usize::from(is_transcript),
                chat_count: usize::from(!is_transcript),
            });
        }

        if let Some(last_cluster) = clusters.last_mut()
            && (px_f - last_cluster.center_px) < SEARCH_CLUSTER_MIN_PX
        {
            last_cluster.count += 1;
            last_cluster.has_transcript |= is_transcript;
            last_cluster.has_chat |= !is_transcript;
        } else {
            clusters.push(SearchHitCluster {
                id: hit.id.clone(),
                center_px: px_f.clamp(0.0, graph_w),
                seek_ms: hit.time_ms,
                count: 1,
                has_transcript: is_transcript,
                has_chat: !is_transcript,
                preview_text: hit.text.clone(),
                author: hit.author.clone(),
            });
        }
    }

    VisibleSearchHits {
        active: true,
        total_hits,
        visible_hits: visible.len(),
        columns,
        clusters,
    }
}

#[derive(Clone, Debug)]
struct ClassMeta {
    name: String,
    color: &'static str,
    is_unknown: bool,
}

#[derive(Clone, Copy, Debug)]
struct IndexedBand {
    start_ms: u64,
    end_ms: u64,
    confidence: f32,
    class_id: u32,
    original_index: u32,
}

fn indexed_beats(
    candidate: &IndexedBand,
    cand_unknown: bool,
    current: &IndexedBand,
    curr_unknown: bool,
) -> bool {
    match (cand_unknown, curr_unknown) {
        (false, true) => true,
        (true, false) => false,
        (true, true) => candidate.original_index < current.original_index,
        (false, false) => {
            candidate.confidence > current.confidence
                || (candidate.confidence == current.confidence
                    && candidate.original_index < current.original_index)
        }
    }
}

/// Source-revision interval index over overlapping audio classification bands.
/// Uses 64-band blocks and a compact max-end segment tree so narrow pan/zoom
/// viewports visit only overlapping blocks while preserving exact tie-breaking.
#[derive(Debug, Default)]
struct ClassificationIndex {
    classes: Vec<ClassMeta>,
    bands: Vec<IndexedBand>,
    block_max_end: Vec<u64>,
    tree_size: usize,
}

impl ClassificationIndex {
    fn new(bands: &[ClassificationBand]) -> Self {
        if bands.is_empty() {
            return Self::default();
        }
        let mut class_ids: HashMap<&str, u32> = HashMap::new();
        let mut classes: Vec<ClassMeta> = Vec::new();
        let mut indexed: Vec<IndexedBand> = Vec::with_capacity(bands.len());
        for (original_index, band) in bands.iter().enumerate() {
            let class_id = if let Some(&existing) = class_ids.get(band.class_name.as_str()) {
                existing
            } else {
                let next = u32::try_from(classes.len()).expect("class count exceeds u32::MAX");
                class_ids.insert(band.class_name.as_str(), next);
                classes.push(ClassMeta {
                    name: band.class_name.clone(),
                    color: class_color(&band.class_name),
                    is_unknown: is_unknown_class(&band.class_name),
                });
                next
            };
            indexed.push(IndexedBand {
                start_ms: band.start_ms,
                end_ms: band.end_ms,
                confidence: band.confidence,
                class_id,
                original_index: u32::try_from(original_index)
                    .expect("classification band count exceeds u32::MAX"),
            });
        }
        indexed.sort_by_key(|band| (band.start_ms, band.original_index));

        let block_count = indexed.len().div_ceil(CLASS_BLOCK_SIZE);
        let tree_size = block_count.next_power_of_two();
        let mut block_max_end = vec![0_u64; tree_size * 2];
        for (block_idx, chunk) in indexed.chunks(CLASS_BLOCK_SIZE).enumerate() {
            let mut max_end = 0_u64;
            for band in chunk {
                max_end = max_end.max(band.end_ms);
            }
            block_max_end[tree_size + block_idx] = max_end;
        }
        for node in (1..tree_size).rev() {
            block_max_end[node] = block_max_end[node * 2].max(block_max_end[node * 2 + 1]);
        }

        Self {
            classes,
            bands: indexed,
            block_max_end,
            tree_size,
        }
    }

    fn visit_overlapping_blocks(
        &self,
        node: usize,
        left_block: usize,
        right_block: usize,
        block_limit: usize,
        start_ms: u64,
        visit: &mut impl FnMut(usize),
    ) {
        if left_block >= block_limit || self.block_max_end[node] <= start_ms {
            return;
        }
        if right_block - left_block == 1 {
            visit(left_block);
            return;
        }
        let middle = (left_block + right_block) / 2;
        self.visit_overlapping_blocks(node * 2, left_block, middle, block_limit, start_ms, visit);
        self.visit_overlapping_blocks(
            node * 2 + 1,
            middle,
            right_block,
            block_limit,
            start_ms,
            visit,
        );
    }

    fn summarize_visible(&self, start_ms: u64, end_ms: u64, graph_w: f32) -> VisibleClasses {
        if self.bands.is_empty() || start_ms >= end_ms {
            return VisibleClasses::default();
        }
        let query_end = self.bands.partition_point(|band| band.start_ms < end_ms);
        if query_end == 0 {
            return VisibleClasses::default();
        }

        let col_count = graph_w.ceil().max(1.0) as usize;
        let span = (end_ms - start_ms) as f64;
        let scale = graph_w.max(1.0) as f64 / span;

        let mut cols: Vec<Option<(usize, bool)>> = vec![None; col_count];
        let mut class_stats: Vec<(usize, f32)> = vec![(0, f32::NEG_INFINITY); self.classes.len()];
        let mut visible_band_count = 0_usize;
        let mut has_unknown = false;

        let mut process_band = |index: usize, band: &IndexedBand| {
            if band.end_ms <= start_ms || band.start_ms >= end_ms {
                return;
            }
            visible_band_count += 1;
            let class_idx = band.class_id as usize;
            let unknown = self.classes[class_idx].is_unknown;
            if unknown {
                has_unknown = true;
            }
            let stat = &mut class_stats[class_idx];
            if stat.0 == 0 || band.confidence > stat.1 {
                stat.1 = band.confidence;
            }
            stat.0 += 1;

            let clipped_start = band.start_ms.max(start_ms) - start_ms;
            let clipped_end = band.end_ms.min(end_ms) - start_ms;
            if clipped_end <= clipped_start {
                return;
            }
            let left = ((clipped_start as f64 * scale).floor() as usize).min(col_count - 1);
            let right = ((clipped_end as f64 * scale).ceil() as usize)
                .max(left + 1)
                .min(col_count);

            for slot in &mut cols[left..right] {
                match *slot {
                    None => *slot = Some((index, unknown)),
                    Some((curr_idx, curr_unknown)) => {
                        if indexed_beats(band, unknown, &self.bands[curr_idx], curr_unknown) {
                            *slot = Some((index, unknown));
                        }
                    }
                }
            }
        };

        if start_ms == 0 {
            for (index, band) in self.bands[..query_end].iter().enumerate() {
                process_band(index, band);
            }
        } else {
            let block_limit = query_end.div_ceil(CLASS_BLOCK_SIZE);
            self.visit_overlapping_blocks(
                1,
                0,
                self.tree_size,
                block_limit,
                start_ms,
                &mut |block_idx| {
                    let slice_start = block_idx * CLASS_BLOCK_SIZE;
                    let slice_end = (slice_start + CLASS_BLOCK_SIZE).min(query_end);
                    for (offset, band) in self.bands[slice_start..slice_end].iter().enumerate() {
                        process_band(slice_start + offset, band);
                    }
                },
            );
        }

        if visible_band_count == 0 {
            return VisibleClasses::default();
        }

        let mut runs: Vec<ClassRun> = Vec::new();
        let mut col = 0;
        while col < col_count {
            let Some((idx, unknown)) = cols[col] else {
                col += 1;
                continue;
            };
            let band = &self.bands[idx];
            let meta = &self.classes[band.class_id as usize];
            let run_start_col = col;
            let mut min_start = band.start_ms;
            let mut max_end = band.end_ms;
            let mut max_conf = band.confidence;
            col += 1;
            while col < col_count {
                let Some((next_idx, _)) = cols[col] else {
                    break;
                };
                let next_band = &self.bands[next_idx];
                if next_band.class_id == band.class_id {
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
                    class_name: meta.name.clone(),
                    color: meta.color,
                    confidence: max_conf,
                    is_unknown: unknown,
                });
            }
        }

        let mut legend: Vec<ClassLegendEntry> = class_stats
            .into_iter()
            .enumerate()
            .filter_map(|(class_idx, (visible_bands, max_confidence))| {
                if visible_bands == 0 {
                    return None;
                }
                let meta = &self.classes[class_idx];
                Some(ClassLegendEntry {
                    class_name: meta.name.clone(),
                    color: meta.color,
                    max_confidence,
                    visible_bands,
                    is_unknown: meta.is_unknown,
                })
            })
            .collect();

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
}

#[derive(Debug, Default)]
struct SearchCache {
    chat_lower: Vec<String>,
    transcript_lower: Vec<String>,
    text_indexed: bool,
    query: String,
    source_filter: String,
    chat_delay_ms: i64,
    hits: Vec<TimelineSearchHit>,
}

impl SearchCache {
    fn clear_all(&mut self) {
        self.chat_lower.clear();
        self.transcript_lower.clear();
        self.text_indexed = false;
        self.query.clear();
        self.source_filter.clear();
        self.chat_delay_ms = 0;
        self.hits.clear();
    }

    fn matches(&self, query: &str, source_filter: &str, chat_delay_ms: i64) -> bool {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return self.query.is_empty();
        }
        self.query == trimmed
            && self.source_filter == source_filter
            && self.chat_delay_ms == chat_delay_ms
    }

    fn sync(&mut self, snapshot: &Snapshot, query: &str, source_filter: &str) {
        let trimmed = query.trim();
        let delay = snapshot.settings.chat_delay_ms;
        if self.matches(trimmed, source_filter, delay) {
            return;
        }
        if trimmed.is_empty() {
            self.query.clear();
            self.source_filter.clear();
            self.chat_delay_ms = delay;
            self.hits.clear();
            return;
        }
        if !self.text_indexed {
            self.chat_lower = snapshot
                .project
                .chat
                .iter()
                .map(|m| m.text.to_lowercase())
                .collect();
            self.transcript_lower = snapshot
                .project
                .transcript
                .iter()
                .map(|s| s.text.to_lowercase())
                .collect();
            self.text_indexed = true;
        }
        self.hits = collect_search_hits(
            &snapshot.project,
            delay,
            trimmed,
            source_filter,
            Some(&self.chat_lower),
            Some(&self.transcript_lower),
        );
        self.query = trimmed.to_string();
        self.source_filter = source_filter.to_string();
        self.chat_delay_ms = delay;
    }
}

/// Per-window source-revision index backing cold timeline pan and zoom.
/// Owned inside `State` (no global static UI cache) and rebuilt only when source identity
/// or project contents change.
#[derive(Debug)]
pub(crate) struct TimelineIndex {
    project_id: String,
    project_revision: u64,
    duration_ms: u64,
    chat_len: usize,
    transcript_len: usize,
    classifications_len: usize,
    chat: ChatAnalyticsIndex,
    classifications: ClassificationIndex,
    search: SearchCache,
    #[cfg(test)]
    pub(crate) generation: u64,
}

impl TimelineIndex {
    pub(crate) fn new(snapshot: &Snapshot) -> Self {
        let mut index = Self {
            project_id: String::new(),
            project_revision: u64::MAX,
            duration_ms: u64::MAX,
            chat_len: usize::MAX,
            transcript_len: usize::MAX,
            classifications_len: usize::MAX,
            chat: ChatAnalyticsIndex::default(),
            classifications: ClassificationIndex::default(),
            search: SearchCache::default(),
            #[cfg(test)]
            generation: 0,
        };
        index.sync(snapshot);
        index
    }

    pub(crate) fn matches(&self, snapshot: &Snapshot) -> bool {
        self.project_id == snapshot.project.id
            && self.project_revision == snapshot.project_revision
            && self.duration_ms == snapshot.project.duration_ms
            && self.chat_len == snapshot.project.chat.len()
            && self.transcript_len == snapshot.project.transcript.len()
            && self.classifications_len == snapshot.project.classifications.len()
    }

    /// Rebuild only when source identity or project contents change.
    /// Panning, zooming, seeking, and chat delay shifts do not trigger a rebuild.
    pub(crate) fn sync(&mut self, snapshot: &Snapshot) -> bool {
        if self.matches(snapshot) {
            return false;
        }
        self.project_id = snapshot.project.id.clone();
        self.project_revision = snapshot.project_revision;
        self.duration_ms = snapshot.project.duration_ms;
        self.chat_len = snapshot.project.chat.len();
        self.transcript_len = snapshot.project.transcript.len();
        self.classifications_len = snapshot.project.classifications.len();
        self.chat = ChatAnalyticsIndex::new(&snapshot.project);
        self.classifications = ClassificationIndex::new(&snapshot.project.classifications);
        self.search.clear_all();
        #[cfg(test)]
        {
            self.generation = self.generation.wrapping_add(1);
        }
        true
    }

    /// Update the cached full-query timeline search hits for the active query, filter,
    /// and chat delay without rebuilding source analytics indexes.
    pub(crate) fn sync_search(&mut self, snapshot: &Snapshot, query: &str, source_filter: &str) {
        self.sync(snapshot);
        self.search.sync(snapshot, query, source_filter);
    }

    pub(crate) fn summarize_visible_search_hits(
        &self,
        snapshot: &Snapshot,
        query: &str,
        source_filter: &str,
        start_ms: u64,
        end_ms: u64,
        graph_w: f32,
    ) -> VisibleSearchHits {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return VisibleSearchHits::default();
        }
        if self.matches(snapshot)
            && self
                .search
                .matches(trimmed, source_filter, snapshot.settings.chat_delay_ms)
        {
            return summarize_visible_search_hits(
                &self.search.hits,
                true,
                start_ms,
                end_ms,
                graph_w,
            );
        }
        let hits = collect_search_hits(
            &snapshot.project,
            snapshot.settings.chat_delay_ms,
            trimmed,
            source_filter,
            None,
            None,
        );
        summarize_visible_search_hits(&hits, true, start_ms, end_ms, graph_w)
    }

    pub(crate) fn chat_buckets_in_range(
        &self,
        bucket_ms: u64,
        delay_ms: i64,
        start_ms: u64,
        end_ms: u64,
    ) -> Result<Vec<ChatBucket>, CoreError> {
        self.chat
            .buckets_in_range(bucket_ms, delay_ms, start_ms, end_ms)
    }

    pub(crate) fn summarize_visible_classes(
        &self,
        start_ms: u64,
        end_ms: u64,
        graph_w: f32,
    ) -> VisibleClasses {
        self.classifications
            .summarize_visible(start_ms, end_ms, graph_w)
    }

    #[cfg(test)]
    pub(crate) fn visited_classification_bands(&self, start_ms: u64, end_ms: u64) -> usize {
        if self.classifications.bands.is_empty() || start_ms >= end_ms {
            return 0;
        }
        let query_end = self
            .classifications
            .bands
            .partition_point(|band| band.start_ms < end_ms);
        if query_end == 0 {
            return 0;
        }
        if start_ms == 0 {
            return query_end;
        }
        let block_limit = query_end.div_ceil(CLASS_BLOCK_SIZE);
        let mut visited = 0_usize;
        self.classifications.visit_overlapping_blocks(
            1,
            0,
            self.classifications.tree_size,
            block_limit,
            start_ms,
            &mut |block_idx| {
                let slice_start = block_idx * CLASS_BLOCK_SIZE;
                let slice_end = (slice_start + CLASS_BLOCK_SIZE).min(query_end);
                visited += slice_end - slice_start;
            },
        );
        visited
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::*;
    use super::super::{
        AUDIO_EVENTS_BUILDS, CHAT_BUILDS, HEADER_BUILDS, SEARCH_BUILDS, THUMB_BUILDS,
        TIMELINE_HEIGHT, WAVEFORM_BUILDS, parse_hex_rgb, resolve_marker_color,
    };
    use super::{
        AudioClassProvenance, TimelineIndex, audio_class_provenance, collect_search_hits,
        format_class_legend_hover, format_class_legend_short, project_waveform_columns,
        select_waveform_peaks, summarize_visible_classes, summarize_visible_search_hits,
        visible_chat_buckets, visible_waveform_slice,
    };
    use cliptit_core::{
        ChatBucket, ChatMessage, ClassificationBand, Engine, Marker, Project, Provenance,
        SearchSource, TranscriptSpan, WaveformLevel, WaveformPeak, Word, chat_buckets,
        chat_buckets_in_range,
    };
    use rune::{Env, Runtime, thread_cpu_mark, thread_cpu_since};
    use std::time::Instant;

    const SEEK_SURFACE_KEYS: [&str; 7] = [
        "timeline-ruler",
        "timeline-markers",
        "timeline-thumbnails",
        "timeline-waveform",
        "timeline-audio-events",
        "timeline-chat-activity",
        "timeline-search-hits",
    ];

    fn reset_build_counters() {
        HEADER_BUILDS.with(|c| c.set(0));
        THUMB_BUILDS.with(|c| c.set(0));
        WAVEFORM_BUILDS.with(|c| c.set(0));
        AUDIO_EVENTS_BUILDS.with(|c| c.set(0));
        CHAT_BUILDS.with(|c| c.set(0));
        SEARCH_BUILDS.with(|c| c.set(0));
    }

    fn build_counters() -> (usize, usize, usize, usize, usize, usize) {
        (
            HEADER_BUILDS.with(|c| c.get()),
            THUMB_BUILDS.with(|c| c.get()),
            WAVEFORM_BUILDS.with(|c| c.get()),
            AUDIO_EVENTS_BUILDS.with(|c| c.get()),
            CHAT_BUILDS.with(|c| c.get()),
            SEARCH_BUILDS.with(|c| c.get()),
        )
    }

    fn timeline_runtime(project: Project, width: f32) -> Runtime<State> {
        let mut rt = Runtime::new(
            make_state(project),
            |s: &State, cx: &mut Cx<State>| super::super::view(s, cx.window_size().0),
            (width, TIMELINE_HEIGHT),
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
            (width, TIMELINE_HEIGHT),
            Env::new(true, 1.0),
        );
        fresh.frame(0.0);
        HEADER_BUILDS.with(|c| c.set(saved.0));
        THUMB_BUILDS.with(|c| c.set(saved.1));
        WAVEFORM_BUILDS.with(|c| c.set(saved.2));
        AUDIO_EVENTS_BUILDS.with(|c| c.set(saved.3));
        CHAT_BUILDS.with(|c| c.set(saved.4));
        SEARCH_BUILDS.with(|c| c.set(saved.5));

        assert_eq!(
            rt.instances().len(),
            fresh.instances().len(),
            "step={step}: cached timeline GPU instance count must match fresh uncached render"
        );
        let cached_legend = rt
            .elements()
            .into_iter()
            .find(|el| el.key.as_deref() == Some("timeline-audio-events-legend"))
            .expect("cached legend missing");
        let fresh_legend = fresh
            .elements()
            .into_iter()
            .find(|el| el.key.as_deref() == Some("timeline-audio-events-legend"))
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
            .find(|el| el.key.as_deref() == Some("timeline-audio-events-legend"))
            .expect("timeline-audio-events-legend must be rendered");
        let help = legend_el.help.as_deref().unwrap_or("");
        assert!(help.contains("Unknown"));
        assert!(help.contains('%'));
    }

    #[test]
    fn warm_playback_caches_lanes_while_updating_playhead_and_slider_a11y() {
        let project = Engine::demo().snapshot().project;
        reset_build_counters();
        let mut rt = timeline_runtime(project, 1480.0);
        assert_eq!(build_counters(), (1, 1, 1, 1, 1, 1));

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
                (1, 1, 1, 1, 1, 1),
                "warm playhead ticks must not rebuild stable timeline lanes"
            );
            let values = slider_a11y_values(&rt);
            assert_eq!(
                values.len(),
                SEEK_SURFACE_KEYS.len(),
                "all timeline seek surface sliders must exist"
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
        assert_eq!(build_counters(), (1, 1, 1, 1, 1, 1));
        assert_matches_fresh_timeline(&mut rt, 1480.0, "initial");

        // 1. Chat delay offset change invalidates chat & search lanes ONLY (header/thumbs/waveform/audio events stay cached).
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
        assert_eq!(build_counters(), (1, 1, 1, 1, 2, 2));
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
        assert_eq!(build_counters(), (2, 2, 2, 2, 3, 3));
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
        assert_eq!(build_counters(), (3, 3, 3, 3, 4, 4));
        assert_matches_fresh_timeline(&mut rt, 1480.0, "set_zoom");

        // 4. Width resize invalidates all lanes.
        rt.set_viewport((1120.0, TIMELINE_HEIGHT), 1.0);
        rt.frame(1.0 / 30.0);
        assert_eq!(build_counters(), (4, 4, 4, 4, 5, 5));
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
        assert_eq!(build_counters(), (5, 5, 5, 5, 6, 6));
        assert_matches_fresh_timeline(&mut rt, 1120.0, "import_project");
        let legend = rt
            .elements()
            .into_iter()
            .find(|el| el.key.as_deref() == Some("timeline-audio-events-legend"))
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
            "timeline-ruler",
            "timeline-markers",
            "timeline-thumbnails",
            "timeline-waveform",
            "timeline-audio-events",
            "timeline-chat-activity",
            "timeline-search-hits",
            "timeline-navigator",
            "timeline-audio-events-legend",
            "timeline-audio-events-provenance",
        ] {
            assert!(rt.find(key).is_some(), "Expected automation key {key}");
        }
        assert!(
            rt.find("engagement").is_none(),
            "Removed Chat engagement lane must not render"
        );

        let duration = rt.state.snapshot.project.duration_ms;
        // Clicking each seek surface seeks the shared Engine playhead.
        // For timeline-markers, click at 25% so we test the empty markers track rather than demo-marker-duck at midpoint.
        for key in SEEK_SURFACE_KEYS {
            rt.state.seek(0);
            rt.invalidate();
            rt.frame(1.0 / 30.0);
            if key == "timeline-markers" {
                let rect = rt.presented(key).unwrap().0;
                let click_x = rect[0] + rect[2] * 0.25;
                let click_y = rect[1] + rect[3] * 0.5;
                rt.pointer_down(click_x, click_y);
                rt.pointer_up(click_x, click_y);
                rt.frame(1.0 / 30.0);
                assert!(
                    rt.state
                        .engine
                        .snapshot()
                        .transport
                        .position_ms
                        .abs_diff(duration / 4)
                        < 2_000,
                    "clicking empty area on {key} must seek shared core playhead"
                );
            } else {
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
        }

        // Core API seek reflects in timeline slider a11y values.
        rt.state
            .engine
            .execute_json(json!({"command": "seek", "position_ms": 210_000}))
            .unwrap();
        rt.state.refresh();
        rt.invalidate();
        rt.frame(1.0 / 30.0);
        assert_eq!(
            slider_a11y_values(&rt),
            vec![210_000.0; SEEK_SURFACE_KEYS.len()]
        );

        // Zoom controls and navigator drag route through core set_zoom.
        click_key(&mut rt, "zoom-in");
        let zoomed_span = rt.state.snapshot.timeline.end_ms - rt.state.snapshot.timeline.start_ms;
        assert!(zoomed_span < duration);

        // Drag navigator toward the right side of the timeline.
        let (nav_x, nav_y) = rt.find("timeline-navigator").unwrap();
        rt.pointer_down(nav_x + 200.0, nav_y);
        rt.pointer_up(nav_x + 200.0, nav_y);
        rt.frame(1.0 / 30.0);
        assert!(rt.state.snapshot.timeline.start_ms > 210_000);

        click_key(&mut rt, "zoom-fit");
        assert_eq!(rt.state.snapshot.timeline.start_ms, 0);
        assert_eq!(rt.state.snapshot.timeline.end_ms, duration);
    }

    #[test]
    fn windowed_timeline_index_matches_canonical_counts_scale_offsets_and_classes() {
        let mut project = synthetic_4h_demo_project();
        // Inject overlapping unsorted bands with tied confidences and Unknown ties
        // to verify ClassificationIndex preserves exact tie-breaking order.
        project.classifications.push(ClassificationBand {
            id: "tie-first-speech".into(),
            start_ms: 7_202_000,
            end_ms: 7_208_000,
            class_name: "Speech (demo)".into(),
            confidence: 0.99,
            class_id: Some(0),
        });
        project.classifications.push(ClassificationBand {
            id: "tie-second-music".into(),
            start_ms: 7_202_000,
            end_ms: 7_208_000,
            class_name: "Music (demo)".into(),
            confidence: 0.99,
            class_id: Some(132),
        });
        project.classifications.push(ClassificationBand {
            id: "long-background-unknown".into(),
            start_ms: 0,
            end_ms: project.duration_ms,
            class_name: "Unknown (floor)".into(),
            confidence: 0.0,
            class_id: None,
        });

        let snapshot = Engine::new(project.clone()).snapshot();
        let index = TimelineIndex::new(&snapshot);
        let graph_w = 1320.0_f32;
        let viewports = [
            (0_u64, project.duration_ms),
            (7_200_000, 7_230_000),
            (7_200_333, 7_230_333),
            (14_370_500, 14_400_000),
            (500, 5_500),
        ];

        for delay_ms in [-45_000_i64, 0, 30_000] {
            for &(start, end) in &viewports {
                let span = (end - start) as f64;
                let bucket_ms = ((span / 160.0) as u64).max(1_000);
                let full = chat_buckets(&project, bucket_ms, delay_ms).unwrap();
                let expected = visible_chat_buckets(&full, start, end);
                let windowed =
                    chat_buckets_in_range(&project, bucket_ms, delay_ms, start, end).unwrap();
                let indexed = index
                    .chat_buckets_in_range(bucket_ms, delay_ms, start, end)
                    .unwrap();
                assert_eq!(
                    windowed, expected,
                    "windowed buckets diverged at [{start},{end}) delay={delay_ms}"
                );
                assert_eq!(
                    indexed, expected,
                    "indexed buckets diverged at [{start},{end}) delay={delay_ms}"
                );

                // Verify lane normalization scales (max messages and max unique authors) match.
                let expected_max_msg = expected
                    .iter()
                    .map(|b| b.message_count)
                    .max()
                    .unwrap_or(1)
                    .max(1);
                let indexed_max_msg = indexed
                    .iter()
                    .map(|b| b.message_count)
                    .max()
                    .unwrap_or(1)
                    .max(1);
                let expected_max_authors = expected
                    .iter()
                    .map(|b| b.unique_authors)
                    .max()
                    .unwrap_or(1)
                    .max(1);
                let indexed_max_authors = indexed
                    .iter()
                    .map(|b| b.unique_authors)
                    .max()
                    .unwrap_or(1)
                    .max(1);
                assert_eq!(indexed_max_msg, expected_max_msg);
                assert_eq!(indexed_max_authors, expected_max_authors);
            }
        }

        for &(start, end) in &viewports {
            let expected_classes =
                summarize_visible_classes(&project.classifications, start, end, graph_w);
            let indexed_classes = index.summarize_visible_classes(start, end, graph_w);
            assert_eq!(
                indexed_classes, expected_classes,
                "indexed classifications diverged at [{start},{end})"
            );
        }
    }

    #[test]
    fn timeline_index_invalidates_only_on_source_changes_and_stays_isolated_per_window() {
        let mut project_a = Engine::demo().snapshot().project;
        let mut rt = timeline_runtime(project_a.clone(), 1480.0);
        let initial_gen = rt.state.timeline_index.generation;
        assert_eq!(initial_gen, 1);

        // Playback sync, seek, pan/zoom, chat delay shift, and resize must NOT rebuild TimelineIndex.
        for &(start_ms, end_ms) in &[
            (100_000_u64, 130_000_u64),
            (200_333, 230_333),
            (350_000, 380_000),
            (0, project_a.duration_ms),
        ] {
            rt.state
                .dispatch(json!({"command": "set_zoom", "start_ms": start_ms, "end_ms": end_ms}));
            rt.invalidate();
            rt.frame(1.0 / 30.0);
            assert_eq!(rt.state.timeline_index.generation, initial_gen);
        }
        rt.state
            .dispatch(json!({"command": "sync_position", "position_ms": 120_000}));
        rt.state
            .dispatch(json!({"command": "set_chat_delay", "delay_ms": -12_000}));
        rt.set_viewport((1200.0, TIMELINE_HEIGHT), 1.0);
        rt.invalidate();
        rt.frame(1.0 / 30.0);
        assert_eq!(rt.state.timeline_index.generation, initial_gen);
        assert_matches_fresh_timeline(&mut rt, 1200.0, "post_pan_and_delay");

        // Source mutation (add marker -> bumps project_revision) rebuilds TimelineIndex.
        rt.state.dispatch(json!({
            "command": "add_marker",
            "start_ms": 50_000,
            "end_ms": 60_000,
            "label": "Moment"
        }));
        assert_eq!(rt.state.timeline_index.generation, initial_gen + 1);
        assert_matches_fresh_timeline(&mut rt, 1200.0, "post_marker");

        // Replacing the project rebuilds TimelineIndex for this window only.
        let mut rt_other = timeline_runtime(Engine::demo().snapshot().project, 1480.0);
        let other_gen = rt_other.state.timeline_index.generation;
        project_a.id = "distinct-source-b".into();
        project_a.chat.truncate(5);
        rt.state.dispatch(
            json!({"command": "import_project", "project": project_a,"discard_unsaved":true}),
        );
        rt.invalidate();
        rt.frame(1.0 / 30.0);
        assert_eq!(rt.state.timeline_index.generation, initial_gen + 2);
        assert_eq!(rt_other.state.timeline_index.generation, other_gen);
        assert_matches_fresh_timeline(&mut rt, 1200.0, "post_replace_a");
        assert_matches_fresh_timeline(&mut rt_other, 1480.0, "post_replace_other");
    }

    #[test]
    fn cold_30s_pan_work_and_output_stay_bounded_while_preserving_keys_and_a11y() {
        let project = synthetic_4h_demo_project();
        let mut rt = timeline_runtime(project.clone(), 1480.0);
        let index_gen = rt.state.timeline_index.generation;

        // Deterministic algorithmic work bounds on 4h VOD (100k chat, 33k classifications) at 30s zoom:
        let start = 7_200_333_u64;
        let end = start + 30_000;
        let visible_buckets = rt
            .state
            .timeline_index
            .chat_buckets_in_range(1_000, 0, start, end)
            .unwrap();
        assert!(
            visible_buckets.len() <= 31,
            "30s window must allocate <=31 buckets, not 14,400: got {}",
            visible_buckets.len()
        );
        let visited_bands = rt
            .state
            .timeline_index
            .visited_classification_bands(start, end);
        assert!(
            visited_bands <= 256,
            "30s window must visit only overlapping classification blocks out of 33,000 bands: got {visited_bands}"
        );

        // Pan across 10 distinct 30s windows, verifying index reuse, bounded instances,
        // automation keys, slider a11y values, and exact match to fresh uncached render.
        let viewports = cold_pan_30s_viewports(10);
        for (step, &(pan_start, pan_end)) in viewports.iter().enumerate() {
            let playhead = pan_start + 5_000;
            rt.state
                .dispatch(json!({"command": "set_zoom", "start_ms": pan_start, "end_ms": pan_end}));
            rt.state
                .dispatch(json!({"command": "seek", "position_ms": playhead}));
            rt.invalidate();
            rt.frame(1.0 / 30.0);

            assert_eq!(
                rt.state.timeline_index.generation, index_gen,
                "cold pan step {step} must not rebuild source-revision TimelineIndex"
            );
            assert_eq!(
                slider_a11y_values(&rt),
                vec![playhead as f64; SEEK_SURFACE_KEYS.len()]
            );
            assert!(
                rt.instances().len() < 3_000,
                "bounded GPU instances during 30s cold pan: {}",
                rt.instances().len()
            );
        }
        for key in [
            "timeline",
            "zoom-out",
            "zoom-in",
            "zoom-fit",
            "timeline-ruler",
            "timeline-markers",
            "timeline-thumbnails",
            "timeline-waveform",
            "timeline-audio-events",
            "timeline-chat-activity",
            "timeline-search-hits",
            "timeline-navigator",
            "timeline-audio-events-legend",
        ] {
            assert!(
                rt.find(key).is_some(),
                "Expected automation key {key} after cold pan"
            );
        }
        assert_matches_fresh_timeline(&mut rt, 1480.0, "cold_30s_pan_final");
    }

    #[test]
    fn video_thumbnail_strip_sits_above_waveform_shows_real_frames_and_honest_empty_states() {
        let mut rt = timeline_runtime(Engine::demo().snapshot().project, 1480.0);
        let thumb_rect = rt
            .presented("timeline-thumbnails")
            .expect("timeline-thumbnails presented")
            .0;
        let wave_rect = rt
            .presented("timeline-waveform")
            .expect("timeline-waveform presented")
            .0;
        assert!(
            thumb_rect[1] + thumb_rect[3] <= wave_rect[1] + 0.5,
            "Video preview strip must sit above waveform: thumb={thumb_rect:?} wave={wave_rect:?}"
        );

        let demo_status = rt
            .elements()
            .into_iter()
            .find(|el| el.key.as_deref() == Some("timeline-thumbnails-status"))
            .and_then(|el| el.text)
            .expect("demo thumbnail status text missing");
        assert!(
            demo_status.contains("demo") && demo_status.contains("no video"),
            "demo state must be honest and not fake frames: {demo_status}"
        );
        assert!(
            rt.find("timeline-thumb-slot-0").is_none(),
            "no fake thumbnail slots when no media is attached"
        );

        // Unavailable media state displays clear message and no fake tiles.
        rt.state
            .thumbnails
            .set_test_unavailable("Video thumbnails unavailable: clip.mp4 was not found.");
        rt.invalidate();
        rt.frame(1.0 / 30.0);
        let unavail = rt
            .elements()
            .into_iter()
            .find(|el| el.key.as_deref() == Some("timeline-thumbnails-status"))
            .and_then(|el| el.text)
            .expect("unavailable status missing");
        assert!(unavail.contains("not found"), "msg={unavail}");

        // Active decoded frames render in source-aligned slots above waveform.
        let rgba = vec![120u8; (144 * 80 * 4) as usize];
        rt.state.thumbnails.inject_test_frame(0, rgba.clone());
        rt.state.thumbnails.inject_test_frame(60_000, rgba);
        rt.invalidate();
        rt.frame(1.0 / 30.0);
        assert!(
            rt.find("timeline-thumb-slot-0").is_some(),
            "decoded frames should render thumbnail tiles"
        );
        assert!(
            rt.find("timeline-thumbnails-status").is_none(),
            "loading/empty text clears once real frames are decoded"
        );
    }

    #[test]
    fn search_hits_replace_chat_engagement_match_core_timestamps_and_exceed_source_page() {
        // Build a project with 520 matching hits (> SEARCH_PAGE = 200) across chat and transcript.
        let mut project = Project {
            id: "search-timeline-test".into(),
            title: "Search timeline test".into(),
            duration_ms: 600_000,
            ..Project::default()
        };
        for i in 0..320u64 {
            project.chat.push(ChatMessage {
                id: format!("c-{i:03}"),
                author: "viewer".into(),
                author_id: Some("v1".into()),
                author_name: Some("Viewer".into()),
                text: format!("boss phase {i}"),
                time_ms: 5_000 + i * 1_800,
            });
        }
        for i in 0..200u64 {
            let start_ms = 2_000 + i * 2_900;
            project.transcript.push(TranscriptSpan {
                id: format!("t-{i:03}"),
                start_ms,
                end_ms: start_ms + 2_000,
                text: "look at that boss fight".into(),
                words: vec![
                    Word {
                        text: "look".into(),
                        start_ms,
                        end_ms: start_ms + 300,
                    },
                    Word {
                        text: "at".into(),
                        start_ms: start_ms + 350,
                        end_ms: start_ms + 500,
                    },
                    Word {
                        text: "that".into(),
                        start_ms: start_ms + 550,
                        end_ms: start_ms + 800,
                    },
                    Word {
                        text: "boss".into(),
                        start_ms: start_ms + 900,
                        end_ms: start_ms + 1_300,
                    },
                    Word {
                        text: "fight".into(),
                        start_ms: start_ms + 1_350,
                        end_ms: start_ms + 2_000,
                    },
                ],
            });
        }

        let engine = Engine::new(project.clone());
        // Verify exact timestamp parity with core Command::Search across positive/zero/negative chat_delay_ms.
        for delay_ms in [-12_000_i64, 0, 15_000] {
            engine
                .execute_json(json!({"command": "set_chat_delay", "delay_ms": delay_ms}))
                .unwrap();
            let core_page = engine.search("boss", SearchSource::All, 1_000, 0).unwrap();
            assert_eq!(core_page.total, 520);
            let snap = engine.snapshot();
            let timeline_hits = collect_search_hits(
                &snap.project,
                snap.settings.chat_delay_ms,
                "boss",
                "all",
                None,
                None,
            );
            assert_eq!(timeline_hits.len(), core_page.hits.len());
            for (tl, core) in timeline_hits.iter().zip(&core_page.hits) {
                assert_eq!(tl.id, core.id);
                assert_eq!(tl.source, core.source);
                assert_eq!(tl.time_ms, core.time_ms);
            }
        }

        // Verify live timeline rendering, full-query count (520 > 200 page), clicking seeks,
        // transient separation from saved markers, and clearing/project switch cleanup.
        let mut rt = timeline_runtime(project.clone(), 1480.0);
        let initial_markers = rt.state.snapshot.project.markers.len();
        assert!(!rt.state.snapshot.dirty);
        assert!(rt.find("timeline-search-hit-0").is_none());

        rt.state.search = TextEdit::new("boss");
        rt.state
            .timeline_index
            .sync_search(&rt.state.snapshot, "boss", rt.state.source_filter);
        rt.invalidate();
        rt.frame(1.0 / 30.0);

        let status = rt
            .elements()
            .into_iter()
            .find(|el| el.key.as_deref() == Some("timeline-search-status"))
            .and_then(|el| el.text)
            .expect("search status missing");
        assert_eq!(status, "520 HITS / ALL");
        assert!(
            rt.find("timeline-search-hit-0").is_some(),
            "search hit pins should render"
        );
        // Transient search markers must not touch saved markers or dirty flag.
        assert_eq!(rt.state.snapshot.project.markers.len(), initial_markers);
        assert!(!rt.state.snapshot.dirty);

        // Clicking a search hit seeks to its exact timestamp.
        rt.state.seek(0);
        rt.invalidate();
        rt.frame(1.0 / 30.0);
        let first_hit_ms = collect_search_hits(&project, 0, "boss", "all", None, None)[0].time_ms;
        click_key(&mut rt, "timeline-search-hit-0");
        assert_eq!(
            rt.state.engine.snapshot().transport.position_ms,
            first_hit_ms
        );

        // Bounded density even on 100k matching hits.
        let dense_project = synthetic_4h_demo_project();
        let dense_hits = collect_search_hits(&dense_project, 0, "a", "all", None, None);
        assert!(dense_hits.len() > 10_000);
        let summarized =
            summarize_visible_search_hits(&dense_hits, true, 0, dense_project.duration_ms, 1320.0);
        assert!(summarized.columns.len() <= 1320);
        assert!(summarized.clusters.len() <= 200);

        // Clearing query removes transient hits immediately.
        rt.state.search = TextEdit::new("");
        rt.state
            .timeline_index
            .sync_search(&rt.state.snapshot, "", rt.state.source_filter);
        rt.invalidate();
        rt.frame(1.0 / 30.0);
        assert!(rt.find("timeline-search-hit-0").is_none());
        let cleared_status = rt
            .elements()
            .into_iter()
            .find(|el| el.key.as_deref() == Some("timeline-search-status"))
            .and_then(|el| el.text)
            .unwrap();
        assert_eq!(cleared_status, "INACTIVE");

        // Switching to a new project updates search hits for the new project.
        rt.state.search = TextEdit::new("boss");
        let empty_project = Project {
            id: "fresh-empty-proj".into(),
            duration_ms: 60_000,
            ..Project::default()
        };
        rt.state.dispatch(json!({
            "command": "import_project",
            "project": empty_project,
            "discard_unsaved": true
        }));
        rt.state
            .timeline_index
            .sync_search(&rt.state.snapshot, "boss", rt.state.source_filter);
        rt.invalidate();
        rt.frame(1.0 / 30.0);
        assert!(rt.find("timeline-search-hit-0").is_none());
        let new_status = rt
            .elements()
            .into_iter()
            .find(|el| el.key.as_deref() == Some("timeline-search-status"))
            .and_then(|el| el.text)
            .unwrap();
        assert_eq!(new_status, "0 HITS / ALL");
    }

    #[test]
    fn audio_events_lane_distinguishes_real_model_demo_imported_and_missing_data() {
        // 1. Real YAMNet model provenance.
        let real_project = Project {
            id: "real-yamnet".into(),
            duration_ms: 120_000,
            is_demo: false,
            classifications_provenance: Some(Provenance {
                model_id: "google/yamnet/1".into(),
                runtime: "tensorflow/2.18.0".into(),
                timestamp_granularity: "frame".into(),
                ..Provenance::default()
            }),
            classifications: vec![
                ClassificationBand {
                    id: "b1".into(),
                    start_ms: 0,
                    end_ms: 40_000,
                    class_name: "Speech".into(),
                    confidence: 0.91,
                    class_id: Some(0),
                },
                ClassificationBand {
                    id: "b2".into(),
                    start_ms: 40_000,
                    end_ms: 80_000,
                    class_name: "Laughter".into(),
                    confidence: 0.87,
                    class_id: Some(13),
                },
            ],
            ..Project::default()
        };
        assert_eq!(
            audio_class_provenance(&real_project),
            AudioClassProvenance::Model {
                model_id: "google/yamnet/1".into(),
                runtime: "tensorflow/2.18.0".into()
            }
        );
        let rt_real = timeline_runtime(real_project, 1480.0);
        let wave_rect = rt_real.presented("timeline-waveform").unwrap().0;
        let events_rect = rt_real.presented("timeline-audio-events").unwrap().0;
        assert!(
            events_rect[1] >= wave_rect[1] + wave_rect[3] - 0.5,
            "Audio events lane must sit below waveform without obscuring peaks"
        );
        let prov_el = rt_real
            .elements()
            .into_iter()
            .find(|el| el.key.as_deref() == Some("timeline-audio-events-provenance"))
            .unwrap();
        assert_eq!(prov_el.text.as_deref(), Some("MODEL / YAMNET"));
        assert!(
            prov_el
                .help
                .as_deref()
                .unwrap_or("")
                .contains("google/yamnet/1")
        );
        // Wide runs expose readable inline class label + confidence.
        let all_text: String = rt_real
            .elements()
            .into_iter()
            .filter_map(|el| el.text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            all_text.contains("Speech 91%"),
            "missing inline Speech label"
        );
        assert!(
            all_text.contains("Laughter 87%"),
            "missing inline Laughter label"
        );

        // 2. Synthetic demo data never claims model inference.
        let demo = Engine::demo().snapshot().project;
        assert_eq!(audio_class_provenance(&demo), AudioClassProvenance::Demo);
        let rt_demo = timeline_runtime(demo, 1480.0);
        let demo_prov = rt_demo
            .elements()
            .into_iter()
            .find(|el| el.key.as_deref() == Some("timeline-audio-events-provenance"))
            .unwrap();
        assert_eq!(demo_prov.text.as_deref(), Some("SYNTHETIC DEMO"));
        assert!(
            demo_prov
                .help
                .as_deref()
                .unwrap_or("")
                .contains("no model inference")
        );

        // 3. Unattributed imported classifications do not claim YAMNet inference.
        let unattributed = Project {
            id: "unattributed".into(),
            duration_ms: 60_000,
            is_demo: false,
            classifications_provenance: None,
            classifications: vec![ClassificationBand {
                id: "u1".into(),
                start_ms: 0,
                end_ms: 20_000,
                class_name: "Cheering".into(),
                confidence: 0.75,
                class_id: None,
            }],
            ..Project::default()
        };
        assert_eq!(
            audio_class_provenance(&unattributed),
            AudioClassProvenance::ImportedUnattributed
        );

        // 4. Missing classifications render clear unavailable state.
        let missing = Project {
            id: "no-classes".into(),
            duration_ms: 60_000,
            ..Project::default()
        };
        assert_eq!(
            audio_class_provenance(&missing),
            AudioClassProvenance::Missing
        );
        let rt_missing = timeline_runtime(missing, 1480.0);
        let missing_prov = rt_missing
            .elements()
            .into_iter()
            .find(|el| el.key.as_deref() == Some("timeline-audio-events-provenance"))
            .unwrap();
        assert_eq!(missing_prov.text.as_deref(), Some("UNAVAILABLE"));
        assert!(rt_missing.find("timeline-audio-events-status").is_some());
    }

    #[test]
    fn markers_lane_renders_point_range_and_empty_label_markers_and_validates_hex_color() {
        // Marker colors accept full six-digit hex values.
        assert!(parse_hex_rgb("#71ded5").is_some());
        assert!(parse_hex_rgb("#AABBCC").is_some());
        assert!(parse_hex_rgb("71ded5").is_none());
        assert!(parse_hex_rgb("#abc").is_none());
        assert!(parse_hex_rgb("#zzzzzz").is_none());
        assert_eq!(resolve_marker_color(None), c(AMBER));
        assert_eq!(resolve_marker_color(Some("invalid")), c(AMBER));
        assert_eq!(resolve_marker_color(Some("#71ded5")), c("#71ded5"));

        // Inject point marker, empty-label point marker, and range marker directly into snapshot
        // to test point and range marker visibility.
        let project = Project {
            id: "markers-contract".into(),
            duration_ms: 100_000,
            markers: vec![Marker {
                id: "range-1".into(),
                start_ms: 10_000,
                end_ms: 25_000,
                label: "Saved range".into(),
                color: Some("#71DED5".into()),
            }],
            ..Project::default()
        };
        let mut rt = timeline_runtime(project, 1480.0);
        rt.state.snapshot.project.markers.push(Marker {
            id: "point-labeled".into(),
            start_ms: 50_000,
            end_ms: 50_000,
            label: "Beat drop".into(),
            color: None,
        });
        rt.state.snapshot.project.markers.push(Marker {
            id: "point-empty".into(),
            start_ms: 80_000,
            end_ms: 80_000,
            label: String::new(),
            color: None,
        });
        rt.state.snapshot.project.markers.push(Marker {
            id: "range-empty".into(),
            start_ms: 85_000,
            end_ms: 95_000,
            label: String::new(),
            color: None,
        });
        rt.state.snapshot.project_revision = rt.state.snapshot.project_revision.wrapping_add(1);
        rt.invalidate();
        rt.frame(1.0 / 30.0);

        let all_text: String = rt
            .elements()
            .into_iter()
            .filter_map(|el| el.text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all_text.contains("Markers"));
        assert!(all_text.contains("M / I-O"));
        assert!(!all_text.contains("Clip candidates"));

        for key in [
            "timeline-marker-range-1",
            "timeline-marker-point-labeled",
            "timeline-marker-point-empty",
            "timeline-marker-range-empty",
        ] {
            assert!(rt.find(key).is_some(), "Marker {key} must be visible");
        }

        // Clicking a marker seeks via State::seek_marker (playhead starts at 0).
        assert_eq!(rt.state.engine.snapshot().transport.position_ms, 0);
        click_key(&mut rt, "timeline-marker-point-labeled");
        assert_eq!(rt.state.engine.snapshot().transport.position_ms, 50_000);
    }

    #[test]
    fn all_timeline_seek_surfaces_and_controls_keep_timeline_prefixed_focus() {
        let mut project = Engine::demo().snapshot().project;
        project.duration_ms = 720_000;
        let state = make_state(project);
        let mut rt = Runtime::new(
            state,
            super::super::super::view,
            (1480.0, 940.0),
            Env::new(true, 1.0),
        );
        rt.poll = Some(super::super::super::poll);
        rt.on_key = Some(super::super::super::on_key);
        rt.frame(0.0);

        // Activate search so search hit pins exist too.
        rt.state.search = TextEdit::new("duck");
        rt.frame(0.016);

        let mut keys_to_test: Vec<String> =
            SEEK_SURFACE_KEYS.iter().map(|k| (*k).to_string()).collect();
        keys_to_test.push("timeline-navigator".to_string());
        keys_to_test.push("timeline-marker-demo-marker-duck".to_string());
        keys_to_test.push("timeline-search-hit-0".to_string());

        let focused_info = |rt: &mut Runtime<State>| -> (Option<String>, bool) {
            let mut key = None;
            let mut within = false;
            rt.update(|_, tx| {
                key = tx.focused().map(str::to_owned);
                within = tx.focus_within("timeline");
            });
            (key, within)
        };

        for key in &keys_to_test {
            // Focus the search box first, then click the timeline surface.
            rt.update(|_, tx| tx.focus("source-search", true));
            rt.frame(0.016);
            assert_eq!(focused_info(&mut rt).0.as_deref(), Some("source-search"));

            click_key(&mut rt, key);
            let (focused, within_timeline) = focused_info(&mut rt);
            let focused = focused.unwrap_or_else(|| panic!("Clicking {key} dropped focus"));
            assert!(
                focused.starts_with("timeline"),
                "Clicking {key} must keep focus on a timeline-prefixed key, got {focused:?}"
            );
            assert!(
                within_timeline,
                "Clicking {key} must keep focus within timeline container"
            );
        }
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
                color: None,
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
                (1480.0, TIMELINE_HEIGHT),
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

    fn summarize_samples(
        label: &str,
        cpu_samples_ms: &mut [f64],
        wall_samples_ms: &mut [f64],
        instances: Option<usize>,
    ) {
        let frames = cpu_samples_ms.len();
        let total_cpu_ms: f64 = cpu_samples_ms.iter().sum();
        let total_wall_ms: f64 = wall_samples_ms.iter().sum();
        cpu_samples_ms.sort_by(f64::total_cmp);
        wall_samples_ms.sort_by(f64::total_cmp);
        let median_cpu = cpu_samples_ms[frames / 2];
        let p95_cpu = cpu_samples_ms[(frames * 95) / 100];
        let median_wall = wall_samples_ms[frames / 2];
        let mean_cpu = total_cpu_ms / frames as f64;
        let mean_wall = total_wall_ms / frames as f64;
        if let Some(instances) = instances {
            eprintln!(
                "[BENCH-COLD] {label} ({frames}f): mean_cpu={mean_cpu:.3}ms median_cpu={median_cpu:.3}ms p95_cpu={p95_cpu:.3}ms mean_wall={mean_wall:.3}ms median_wall={median_wall:.3}ms | instances={instances}"
            );
        } else {
            eprintln!(
                "[BENCH-STAGE] {label} ({frames}f): mean_cpu={mean_cpu:.3}ms median_cpu={median_cpu:.3}ms p95_cpu={p95_cpu:.3}ms mean_wall={mean_wall:.3}ms median_wall={median_wall:.3}ms"
            );
        }
    }

    fn measure_cold_viewports(label: &str, rt: &mut Runtime<State>, viewports: &[(u64, u64)]) {
        // Warm up initial font shaping and layout once before measuring pan/zoom misses.
        rt.invalidate();
        rt.frame(1.0 / 30.0);

        let mut cpu_samples_ms = Vec::with_capacity(viewports.len());
        let mut wall_samples_ms = Vec::with_capacity(viewports.len());
        for &(start_ms, end_ms) in viewports {
            rt.state
                .engine
                .execute_json(
                    json!({"command": "set_zoom", "start_ms": start_ms, "end_ms": end_ms}),
                )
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
        let instances = rt.instances().len();
        summarize_samples(
            label,
            &mut cpu_samples_ms,
            &mut wall_samples_ms,
            Some(instances),
        );
    }

    fn cold_pan_full_4h_viewports(duration_ms: u64, frames: usize) -> Vec<(u64, u64)> {
        let span = duration_ms - 60_000;
        (0..frames)
            .map(|step| {
                let start_ms = (step as u64 + 1) * 2_000;
                (start_ms, start_ms + span)
            })
            .collect()
    }

    fn cold_pan_30s_viewports(frames: usize) -> Vec<(u64, u64)> {
        (0..frames)
            .map(|step| {
                let start_ms = 1_000_000 + step as u64 * 100_000 + (step as u64 * 137) % 997;
                (start_ms, start_ms + 30_000)
            })
            .collect()
    }

    fn cold_zoom_sweep_viewports(duration_ms: u64, frames: usize) -> Vec<(u64, u64)> {
        let center = duration_ms / 2;
        let min_span = 30_000_f64;
        let max_span = duration_ms as f64;
        (0..frames)
            .map(|step| {
                let t = step as f64 / (frames.saturating_sub(1).max(1)) as f64;
                let span = (max_span * (min_span / max_span).powf(t))
                    .round()
                    .clamp(min_span, max_span) as u64;
                let start_ms = center.saturating_sub(span / 2).min(duration_ms - span);
                (start_ms, start_ms + span)
            })
            .collect()
    }

    #[test]
    #[ignore = "run explicitly with --ignored --nocapture for 4h VOD cold pan/zoom benchmark measurements"]
    fn benchmark_4h_timeline_cold_pan_zoom() {
        let project = synthetic_4h_demo_project();
        let full_4h_pan = cold_pan_full_4h_viewports(project.duration_ms, 30);
        let zoom_30s_pan = cold_pan_30s_viewports(30);
        let zoom_sweep = cold_zoom_sweep_viewports(project.duration_ms, 30);

        eprintln!(
            "[BENCH-COLD] dataset: duration={}ms chat={} waveform={} levels={} classifications={} markers={} profile={}",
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

        // 1. Isolated timeline Runtime (1480x310).
        {
            let mut rt = Runtime::new(
                make_state(project.clone()),
                |s: &State, cx: &mut Cx<State>| super::super::view(s, cx.window_size().0),
                (1480.0, TIMELINE_HEIGHT),
                Env::new(true, 1.0),
            );
            measure_cold_viewports("timeline_only_full_4h_cold_pan", &mut rt, &full_4h_pan);
            measure_cold_viewports("timeline_only_30s_cold_pan", &mut rt, &zoom_30s_pan);
            measure_cold_viewports("timeline_only_cold_zoom_sweep", &mut rt, &zoom_sweep);
        }

        // 2. Full Studio app view Runtime (1480x940).
        {
            let mut rt = Runtime::new(
                make_state(project.clone()),
                super::super::super::view,
                (1480.0, 940.0),
                Env::new(true, 1.0),
            );
            measure_cold_viewports("full_app_full_4h_cold_pan", &mut rt, &full_4h_pan);
            measure_cold_viewports("full_app_30s_cold_pan", &mut rt, &zoom_30s_pan);
        }

        // 3. Stage-level isolated attribution on the exact same viewports (graph_w = 1320.0).
        let graph_w = 1320.0_f32;
        let snapshot = Engine::new(project.clone()).snapshot();
        let build_wall = Instant::now();
        let build_cpu = thread_cpu_mark();
        let index = TimelineIndex::new(&snapshot);
        let build_cpu_ms = build_cpu.and_then(thread_cpu_since).unwrap_or(0.0) / 1_000_000.0;
        let build_wall_ms = build_wall.elapsed().as_secs_f64() * 1_000.0;
        eprintln!(
            "[BENCH-STAGE] timeline_index_build (1x per source revision): cpu={build_cpu_ms:.3}ms wall={build_wall_ms:.3}ms"
        );

        for (name, viewports) in [
            ("full_4h_cold_pan", &full_4h_pan),
            ("30s_cold_pan", &zoom_30s_pan),
        ] {
            let mut chat_idx_cpu = Vec::with_capacity(viewports.len());
            let mut chat_idx_wall = Vec::with_capacity(viewports.len());
            let mut chat_win_cpu = Vec::with_capacity(viewports.len());
            let mut chat_win_wall = Vec::with_capacity(viewports.len());
            let mut cls_cpu = Vec::with_capacity(viewports.len());
            let mut cls_wall = Vec::with_capacity(viewports.len());
            let mut wave_cpu = Vec::with_capacity(viewports.len());
            let mut wave_wall = Vec::with_capacity(viewports.len());
            let mut sink = 0usize;

            for &(start, end) in viewports {
                let span = (end - start) as f64;
                let bucket_ms = ((span / 160.0) as u64).max(1_000);

                let w = Instant::now();
                let c = thread_cpu_mark();
                let vis = index
                    .chat_buckets_in_range(bucket_ms, 0, start, end)
                    .unwrap();
                sink = sink.wrapping_add(vis.len());
                chat_idx_cpu.push(c.and_then(thread_cpu_since).unwrap_or(0.0) / 1_000_000.0);
                chat_idx_wall.push(w.elapsed().as_secs_f64() * 1_000.0);

                let w = Instant::now();
                let c = thread_cpu_mark();
                let vis_win = chat_buckets_in_range(&project, bucket_ms, 0, start, end).unwrap();
                sink = sink.wrapping_add(vis_win.len());
                chat_win_cpu.push(c.and_then(thread_cpu_since).unwrap_or(0.0) / 1_000_000.0);
                chat_win_wall.push(w.elapsed().as_secs_f64() * 1_000.0);

                let w = Instant::now();
                let c = thread_cpu_mark();
                let classes = index.summarize_visible_classes(start, end, graph_w);
                sink = sink.wrapping_add(classes.runs.len());
                cls_cpu.push(c.and_then(thread_cpu_since).unwrap_or(0.0) / 1_000_000.0);
                cls_wall.push(w.elapsed().as_secs_f64() * 1_000.0);

                let w = Instant::now();
                let c = thread_cpu_mark();
                let peaks = select_waveform_peaks(&project, end - start, graph_w);
                let vis_peaks = visible_waveform_slice(peaks, start, end);
                let cols = project_waveform_columns(vis_peaks, start, end, graph_w);
                sink = sink.wrapping_add(cols.len());
                wave_cpu.push(c.and_then(thread_cpu_since).unwrap_or(0.0) / 1_000_000.0);
                wave_wall.push(w.elapsed().as_secs_f64() * 1_000.0);
            }
            assert!(sink > 0);
            summarize_samples(
                &format!("{name}/chat_analytics_indexed"),
                &mut chat_idx_cpu,
                &mut chat_idx_wall,
                None,
            );
            summarize_samples(
                &format!("{name}/chat_analytics_windowed_unindexed"),
                &mut chat_win_cpu,
                &mut chat_win_wall,
                None,
            );
            summarize_samples(
                &format!("{name}/classifications_indexed"),
                &mut cls_cpu,
                &mut cls_wall,
                None,
            );
            summarize_samples(
                &format!("{name}/waveform"),
                &mut wave_cpu,
                &mut wave_wall,
                None,
            );
        }
    }
}
