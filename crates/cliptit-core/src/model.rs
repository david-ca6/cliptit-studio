use crate::{CoreError, ErrorCode};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

pub const PROJECT_FORMAT_VERSION: u32 = 1;
pub const MAX_PROJECT_BYTES: u64 = 256 * 1_024 * 1_024;
pub const MAX_CHAT_BUCKETS: u64 = 1_000_000;

pub(crate) fn random_id() -> Result<String, CoreError> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| {
        CoreError::new(
            ErrorCode::Io,
            format!("Cannot generate a secure ID: {error}"),
        )
    })?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub format_version: u32,
    pub id: String,
    pub title: String,
    pub duration_ms: u64,
    #[serde(default)]
    pub media_path: Option<String>,
    #[serde(default)]
    pub is_demo: bool,
    #[serde(default)]
    pub chat: Vec<ChatMessage>,
    #[serde(default)]
    pub transcript: Vec<TranscriptSpan>,
    #[serde(default)]
    pub transcript_provenance: Option<Provenance>,
    #[serde(default)]
    pub waveform: Vec<WaveformPeak>,
    #[serde(default)]
    pub waveform_levels: Vec<WaveformLevel>,
    #[serde(default)]
    pub audio_sample_rate: Option<u32>,
    #[serde(default)]
    pub classifications: Vec<ClassificationBand>,
    #[serde(default)]
    pub classifications_provenance: Option<Provenance>,
    #[serde(default)]
    pub markers: Vec<Marker>,
    /// Edited moments by range marker ID. Untouched moments use the source range.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub sequences: HashMap<String, crate::Sequence>,
}

impl Default for Project {
    fn default() -> Self {
        Self {
            format_version: PROJECT_FORMAT_VERSION,
            id: random_id().expect("The operating system must provide secure randomness"),
            title: "Untitled project".into(),
            duration_ms: 0,
            media_path: None,
            is_demo: false,
            chat: Vec::new(),
            transcript: Vec::new(),
            transcript_provenance: None,
            waveform: Vec::new(),
            waveform_levels: Vec::new(),
            audio_sample_rate: None,
            classifications: Vec::new(),
            classifications_provenance: None,
            markers: Vec::new(),
            sequences: HashMap::new(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ChatMessage {
    pub id: String,
    pub author: String,
    #[serde(default)]
    pub author_id: Option<String>,
    #[serde(default)]
    pub author_name: Option<String>,
    pub text: String,
    pub time_ms: u64,
}

impl ChatMessage {
    pub fn author_key(&self) -> &str {
        self.author_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .unwrap_or(&self.author)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Word {
    pub text: String,
    pub start_ms: u64,
    pub end_ms: u64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct TranscriptSpan {
    pub id: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
    #[serde(default)]
    pub words: Vec<Word>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Provenance {
    #[serde(default)]
    pub model_id: String,
    #[serde(default)]
    pub revision: Option<String>,
    #[serde(default)]
    pub runtime: String,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub timestamp_granularity: String,
    #[serde(default)]
    pub generation_parameters: serde_json::Value,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct WaveformPeak {
    pub start_ms: u64,
    pub end_ms: u64,
    pub min: f32,
    pub max: f32,
    pub rms: f32,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct WaveformLevel {
    pub bucket_ms: u64,
    pub peaks: Vec<WaveformPeak>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ClassificationBand {
    pub id: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub class_name: String,
    pub confidence: f32,
    #[serde(default)]
    pub class_id: Option<u32>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TimeRange {
    pub start_ms: u64,
    pub end_ms: u64,
}

/// A point (`start_ms == end_ms`) or half-open range on the source timeline.
/// The label may be empty. `color` is `#RRGGBB`; `None` uses the default marker color.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Marker {
    pub id: String,
    pub start_ms: u64,
    pub end_ms: u64,
    #[serde(default)]
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
}

/// The longest marker label in characters.
pub const MAX_MARKER_LABEL_CHARS: usize = 500;

impl Marker {
    /// True when the marker names one source instant instead of a range.
    pub fn is_point(&self) -> bool {
        self.start_ms == self.end_ms
    }
}

/// Check marker bounds, label length, and color without touching the project.
pub fn validate_marker_fields(
    start_ms: u64,
    end_ms: u64,
    label: &str,
    color: Option<&str>,
    duration_ms: u64,
) -> Result<(), CoreError> {
    if start_ms > end_ms || end_ms > duration_ms {
        return Err(CoreError::validation(
            "Marker must have 0 <= start_ms <= end_ms <= duration_ms",
        ));
    }
    if label.chars().count() > MAX_MARKER_LABEL_CHARS {
        return Err(CoreError::validation(format!(
            "Marker labels must not exceed {MAX_MARKER_LABEL_CHARS} characters"
        )));
    }
    if label.chars().any(|ch| ch.is_control() && ch != '\t') {
        return Err(CoreError::validation(
            "Marker labels must not contain control characters",
        ));
    }
    if let Some(color) = color
        && !is_hex_color(color)
    {
        return Err(CoreError::validation(
            "Marker color must use the #RRGGBB form",
        ));
    }
    Ok(())
}

/// True for `#RRGGBB` with hexadecimal digits in either case.
pub fn is_hex_color(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 7 && bytes[0] == b'#' && bytes[1..].iter().all(u8::is_ascii_hexdigit)
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ChatBucket {
    pub start_ms: u64,
    pub end_ms: u64,
    pub message_count: usize,
    pub unique_authors: usize,
}

/// Apply the same offset used by the source list, search, and analytics.
pub fn adjusted_chat_time(time_ms: u64, delay_ms: i64, duration_ms: u64) -> u64 {
    let shifted = (i128::from(time_ms) + i128::from(delay_ms)).max(0);
    shifted.min(i128::from(duration_ms.saturating_sub(1))) as u64
}

fn bucket_index_range(
    duration_ms: u64,
    bucket_ms: u64,
    start_ms: u64,
    end_ms: u64,
) -> Result<Option<(u64, u64)>, CoreError> {
    if bucket_ms == 0 {
        return Err(CoreError::validation("bucket_ms must be greater than zero"));
    }
    if duration_ms == 0 || start_ms >= end_ms || start_ms >= duration_ms {
        return Ok(None);
    }
    let clamped_end = end_ms.min(duration_ms);
    let first_idx = start_ms / bucket_ms;
    let last_idx_excl = clamped_end.div_ceil(bucket_ms);
    if last_idx_excl - first_idx > MAX_CHAT_BUCKETS {
        return Err(CoreError::validation(
            "The bucket request exceeds 1000000 buckets",
        ));
    }
    Ok(Some((first_idx, last_idx_excl)))
}

/// Partition index of the first item whose adjusted chat timestamp is `>= source_ms`.
/// Requires `items` ordered by raw `time_ms`.
fn slice_partition_for_source_time<T, F>(
    items: &[T],
    time_of: F,
    delay_ms: i64,
    duration_ms: u64,
    source_ms: u64,
) -> usize
where
    F: Fn(&T) -> u64,
{
    if source_ms == 0 || duration_ms == 0 {
        return 0;
    }
    if source_ms >= duration_ms {
        return items.len();
    }
    // For 0 < source_ms < duration_ms, clamping to [0, duration_ms - 1] preserves:
    // adjusted_chat_time(t, delay_ms, duration_ms) < source_ms  iff  t + delay_ms < source_ms.
    let raw_limit = i128::from(source_ms) - i128::from(delay_ms);
    if raw_limit <= 0 {
        return 0;
    }
    if raw_limit > i128::from(u64::MAX) {
        return items.len();
    }
    let raw_limit = raw_limit as u64;
    items.partition_point(|item| time_of(item) < raw_limit)
}

fn empty_buckets(
    duration_ms: u64,
    bucket_ms: u64,
    first_idx: u64,
    last_idx_excl: u64,
) -> Vec<ChatBucket> {
    (first_idx..last_idx_excl)
        .map(|index| ChatBucket {
            start_ms: index * bucket_ms,
            end_ms: index
                .saturating_add(1)
                .saturating_mul(bucket_ms)
                .min(duration_ms),
            message_count: 0,
            unique_authors: 0,
        })
        .collect()
}

fn chat_buckets_unsorted(
    messages: &[ChatMessage],
    duration_ms: u64,
    bucket_ms: u64,
    delay_ms: i64,
    first_idx: u64,
    last_idx_excl: u64,
) -> Vec<ChatBucket> {
    let visible_count = (last_idx_excl - first_idx) as usize;
    let mut authors: Vec<HashSet<&str>> = (0..visible_count).map(|_| HashSet::new()).collect();
    let mut buckets = empty_buckets(duration_ms, bucket_ms, first_idx, last_idx_excl);
    for message in messages {
        let abs_index = adjusted_chat_time(message.time_ms, delay_ms, duration_ms) / bucket_ms;
        if abs_index < first_idx || abs_index >= last_idx_excl {
            continue;
        }
        let rel_index = (abs_index - first_idx) as usize;
        buckets[rel_index].message_count += 1;
        authors[rel_index].insert(message.author_key());
    }
    for (bucket, distinct) in buckets.iter_mut().zip(authors) {
        bucket.unique_authors = distinct.len();
    }
    buckets
}

fn fill_buckets_from_slice(
    all_messages: &[ChatMessage],
    slice: &[ChatMessage],
    duration_ms: u64,
    bucket_ms: u64,
    delay_ms: i64,
    first_idx: u64,
    last_idx_excl: u64,
) -> Vec<ChatBucket> {
    let mut buckets = empty_buckets(duration_ms, bucket_ms, first_idx, last_idx_excl);
    let mut distinct: HashSet<&str> = HashSet::new();
    let mut current_bucket: Option<usize> = None;
    for message in slice {
        let abs_index = adjusted_chat_time(message.time_ms, delay_ms, duration_ms) / bucket_ms;
        if abs_index < first_idx || abs_index >= last_idx_excl {
            continue;
        }
        let rel_index = (abs_index - first_idx) as usize;
        if let Some(prev) = current_bucket {
            if rel_index < prev {
                return chat_buckets_unsorted(
                    all_messages,
                    duration_ms,
                    bucket_ms,
                    delay_ms,
                    first_idx,
                    last_idx_excl,
                );
            }
            if rel_index > prev {
                buckets[prev].unique_authors = distinct.len();
                distinct.clear();
                current_bucket = Some(rel_index);
            }
        } else {
            current_bucket = Some(rel_index);
        }
        buckets[rel_index].message_count += 1;
        distinct.insert(message.author_key());
    }
    if let Some(prev) = current_bucket {
        buckets[prev].unique_authors = distinct.len();
    }
    buckets
}

/// Count messages and distinct stable author IDs in half-open source buckets.
pub fn chat_buckets(
    project: &Project,
    bucket_ms: u64,
    delay_ms: i64,
) -> Result<Vec<ChatBucket>, CoreError> {
    let Some((first_idx, last_idx_excl)) =
        bucket_index_range(project.duration_ms, bucket_ms, 0, project.duration_ms)?
    else {
        return Ok(Vec::new());
    };
    Ok(fill_buckets_from_slice(
        &project.chat,
        &project.chat,
        project.duration_ms,
        bucket_ms,
        delay_ms,
        first_idx,
        last_idx_excl,
    ))
}

/// Count messages and distinct stable author IDs for canonical source buckets
/// overlapping the half-open range `[start_ms, end_ms)`.
///
/// Matches `chat_buckets(project, bucket_ms, delay_ms)` filtered to
/// `bucket.end_ms > start_ms && bucket.start_ms < end_ms`.
/// Requires chat messages ordered by `time_ms`, as enforced by `Project::validate`.
pub fn chat_buckets_in_range(
    project: &Project,
    bucket_ms: u64,
    delay_ms: i64,
    start_ms: u64,
    end_ms: u64,
) -> Result<Vec<ChatBucket>, CoreError> {
    let Some((first_idx, last_idx_excl)) =
        bucket_index_range(project.duration_ms, bucket_ms, start_ms, end_ms)?
    else {
        return Ok(Vec::new());
    };
    let range_start_ms = first_idx * bucket_ms;
    let range_end_ms = last_idx_excl
        .saturating_mul(bucket_ms)
        .min(project.duration_ms);
    let msg_start = slice_partition_for_source_time(
        &project.chat,
        |message| message.time_ms,
        delay_ms,
        project.duration_ms,
        range_start_ms,
    );
    let msg_end = msg_start
        + slice_partition_for_source_time(
            &project.chat[msg_start..],
            |message| message.time_ms,
            delay_ms,
            project.duration_ms,
            range_end_ms,
        );
    Ok(fill_buckets_from_slice(
        &project.chat,
        &project.chat[msg_start..msg_end],
        project.duration_ms,
        bucket_ms,
        delay_ms,
        first_idx,
        last_idx_excl,
    ))
}

/// Source-revision chat analytics index with dense stable author IDs.
///
/// Supports O(log N + K) windowed bucket queries across arbitrary `bucket_ms`
/// and `delay_ms` values without cloning message strings or scanning off-screen chat.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ChatAnalyticsIndex {
    duration_ms: u64,
    times: Vec<u64>,
    authors: Vec<u32>,
    author_count: usize,
}

impl ChatAnalyticsIndex {
    /// Build a compact index for `project`. Rebuilds are needed only when the source changes.
    pub fn new(project: &Project) -> Self {
        let len = project.chat.len();
        let mut author_ids: HashMap<&str, u32> = HashMap::new();
        let mut times = Vec::with_capacity(len);
        let mut authors = Vec::with_capacity(len);
        let mut ordered = true;
        let mut prev_time = 0_u64;
        for message in &project.chat {
            if !times.is_empty() && message.time_ms < prev_time {
                ordered = false;
            }
            prev_time = message.time_ms;
            let key = message.author_key();
            let id = if let Some(&existing) = author_ids.get(key) {
                existing
            } else {
                let next = u32::try_from(author_ids.len())
                    .expect("distinct author count exceeds u32::MAX");
                author_ids.insert(key, next);
                next
            };
            times.push(message.time_ms);
            authors.push(id);
        }
        let author_count = author_ids.len();
        if !ordered {
            let mut pairs: Vec<(u64, u32)> = times.into_iter().zip(authors).collect();
            pairs.sort_by_key(|&(time_ms, _)| time_ms);
            let (sorted_times, sorted_authors): (Vec<u64>, Vec<u32>) = pairs.into_iter().unzip();
            return Self {
                duration_ms: project.duration_ms,
                times: sorted_times,
                authors: sorted_authors,
                author_count,
            };
        }
        Self {
            duration_ms: project.duration_ms,
            times,
            authors,
            author_count,
        }
    }

    pub fn duration_ms(&self) -> u64 {
        self.duration_ms
    }

    pub fn message_count(&self) -> usize {
        self.times.len()
    }

    pub fn unique_author_count(&self) -> usize {
        self.author_count
    }

    /// Count messages and distinct stable author IDs across the full source.
    pub fn buckets(&self, bucket_ms: u64, delay_ms: i64) -> Result<Vec<ChatBucket>, CoreError> {
        self.buckets_in_range(bucket_ms, delay_ms, 0, self.duration_ms)
    }

    /// Count messages and distinct stable author IDs for canonical buckets overlapping
    /// half-open `[start_ms, end_ms)`. Scratch memory is bounded to
    /// `O(visible_buckets + min(unique_authors, visible_messages))`.
    pub fn buckets_in_range(
        &self,
        bucket_ms: u64,
        delay_ms: i64,
        start_ms: u64,
        end_ms: u64,
    ) -> Result<Vec<ChatBucket>, CoreError> {
        let Some((first_idx, last_idx_excl)) =
            bucket_index_range(self.duration_ms, bucket_ms, start_ms, end_ms)?
        else {
            return Ok(Vec::new());
        };
        let visible_count = (last_idx_excl - first_idx) as usize;
        let range_start_ms = first_idx * bucket_ms;
        let range_end_ms = last_idx_excl
            .saturating_mul(bucket_ms)
            .min(self.duration_ms);

        let msg_start = slice_partition_for_source_time(
            &self.times,
            |&time_ms| time_ms,
            delay_ms,
            self.duration_ms,
            range_start_ms,
        );
        let msg_end = msg_start
            + slice_partition_for_source_time(
                &self.times[msg_start..],
                |&time_ms| time_ms,
                delay_ms,
                self.duration_ms,
                range_end_ms,
            );
        let visible_messages = msg_end - msg_start;
        let mut buckets = empty_buckets(self.duration_ms, bucket_ms, first_idx, last_idx_excl);
        if visible_messages == 0 {
            return Ok(buckets);
        }

        // Choose the smaller scratch representation: a generation-stamped author table when
        // visible messages outnumber distinct authors, or a small per-bucket sort buffer otherwise.
        let use_stamp_table = self.author_count > 0 && self.author_count <= visible_messages;
        let mut seen_gen = if use_stamp_table {
            vec![0_u32; self.author_count]
        } else {
            Vec::new()
        };
        let mut scratch_authors: Vec<u32> = Vec::new();
        let mut cur = msg_start;

        for (offset, bucket) in buckets.iter_mut().enumerate() {
            if cur >= msg_end {
                break;
            }
            let next = if offset + 1 == visible_count {
                msg_end
            } else if adjusted_chat_time(self.times[cur], delay_ms, self.duration_ms)
                >= bucket.end_ms
            {
                cur
            } else {
                cur + slice_partition_for_source_time(
                    &self.times[cur..msg_end],
                    |&time_ms| time_ms,
                    delay_ms,
                    self.duration_ms,
                    bucket.end_ms,
                )
            };
            let slice = &self.authors[cur..next];
            bucket.message_count = slice.len();
            bucket.unique_authors = match slice.len() {
                0 => 0,
                1 => 1,
                2 => usize::from(slice[0] != slice[1]) + 1,
                _ if use_stamp_table => {
                    let stamp = (offset as u32) + 1;
                    let mut unique = 0_usize;
                    for &author_id in slice {
                        let slot = &mut seen_gen[author_id as usize];
                        if *slot != stamp {
                            *slot = stamp;
                            unique += 1;
                        }
                    }
                    unique
                }
                _ => {
                    scratch_authors.clear();
                    scratch_authors.extend_from_slice(slice);
                    scratch_authors.sort_unstable();
                    let mut unique = 1_usize;
                    let mut prev = scratch_authors[0];
                    for &author_id in &scratch_authors[1..] {
                        if author_id != prev {
                            unique += 1;
                            prev = author_id;
                        }
                    }
                    unique
                }
            };
            cur = next;
        }
        Ok(buckets)
    }
}

pub(crate) fn validate_range(
    start_ms: u64,
    end_ms: u64,
    duration_ms: u64,
    label: &str,
) -> Result<(), CoreError> {
    if start_ms >= end_ms || end_ms > duration_ms {
        return Err(CoreError::validation(format!(
            "{label} must have 0 <= start_ms < end_ms <= duration_ms"
        )));
    }
    Ok(())
}

fn unique_id<'a>(seen: &mut HashSet<&'a str>, id: &'a str, kind: &str) -> Result<(), CoreError> {
    if id.is_empty() || !seen.insert(id) {
        return Err(CoreError::validation(format!(
            "{kind} IDs must be nonempty and unique: {id}"
        )));
    }
    Ok(())
}

fn validate_peaks(peaks: &[WaveformPeak], duration_ms: u64) -> Result<(), CoreError> {
    let mut previous_end = 0;
    for peak in peaks {
        validate_range(peak.start_ms, peak.end_ms, duration_ms, "Waveform peak")?;
        if peak.start_ms < previous_end
            || !peak.min.is_finite()
            || !peak.max.is_finite()
            || !peak.rms.is_finite()
            || peak.min < -1.0
            || peak.max > 1.0
            || peak.min > peak.max
            || !(0.0..=1.0).contains(&peak.rms)
        {
            return Err(CoreError::validation(
                "Waveform peaks must be ordered, finite, and normalized",
            ));
        }
        previous_end = peak.end_ms;
    }
    Ok(())
}

impl Project {
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.format_version != PROJECT_FORMAT_VERSION {
            return Err(CoreError::new(
                ErrorCode::UnsupportedVersion,
                format!("Unsupported project format version {}", self.format_version),
            ));
        }
        if self.id.is_empty() || self.title.trim().is_empty() {
            return Err(CoreError::validation(
                "Project ID and title must not be empty",
            ));
        }
        if self.media_path.as_ref().is_some_and(|path| path.is_empty()) {
            return Err(CoreError::validation("media_path must not be empty"));
        }
        let mut ids = HashSet::new();
        let mut previous_time = 0;
        for message in &self.chat {
            unique_id(&mut ids, &message.id, "Chat")?;
            if message.time_ms >= self.duration_ms
                || message.time_ms < previous_time
                || message.author_key().is_empty()
            {
                return Err(CoreError::validation(
                    "Chat timestamps must be ordered and inside the source; authors must be present",
                ));
            }
            previous_time = message.time_ms;
        }
        ids.clear();
        let mut previous_start = 0;
        for span in &self.transcript {
            unique_id(&mut ids, &span.id, "Transcript")?;
            validate_range(
                span.start_ms,
                span.end_ms,
                self.duration_ms,
                "Transcript span",
            )?;
            if span.start_ms < previous_start {
                return Err(CoreError::validation(
                    "Transcript spans must be ordered by start_ms",
                ));
            }
            previous_start = span.start_ms;
            let mut word_start = span.start_ms;
            for word in &span.words {
                // Zero-width subwords are retained when an upstream model emits them.
                if word.start_ms < word_start
                    || word.start_ms > word.end_ms
                    || word.end_ms > span.end_ms
                {
                    return Err(CoreError::validation(
                        "Word start timestamps must be monotonic and all word intervals must be inside their transcript span",
                    ));
                }
                word_start = word.start_ms;
            }
        }
        validate_peaks(&self.waveform, self.duration_ms)?;
        let mut resolutions = HashSet::new();
        for level in &self.waveform_levels {
            if level.bucket_ms == 0 || !resolutions.insert(level.bucket_ms) {
                return Err(CoreError::validation(
                    "Waveform resolutions must be positive and unique",
                ));
            }
            validate_peaks(&level.peaks, self.duration_ms)?;
        }
        if self.audio_sample_rate == Some(0) {
            return Err(CoreError::validation("audio_sample_rate must be positive"));
        }
        ids.clear();
        for band in &self.classifications {
            unique_id(&mut ids, &band.id, "Classification")?;
            validate_range(
                band.start_ms,
                band.end_ms,
                self.duration_ms,
                "Classification band",
            )?;
            if band.class_name.trim().is_empty()
                || !band.confidence.is_finite()
                || !(0.0..=1.0).contains(&band.confidence)
            {
                return Err(CoreError::validation(
                    "Class names must be present and confidence must be finite in [0, 1]",
                ));
            }
        }
        ids.clear();
        for marker in &self.markers {
            unique_id(&mut ids, &marker.id, "Marker")?;
            if marker.is_point() && self.sequences.contains_key(&marker.id) {
                return Err(CoreError::validation("Bookmarks cannot own a sequence"));
            }
            validate_marker_fields(
                marker.start_ms,
                marker.end_ms,
                // Stored version-1 labels predate input length and text limits.
                // Keep them readable and resavable without changing user data.
                "",
                marker.color.as_deref(),
                self.duration_ms,
            )?;
        }
        for (id, sequence) in &self.sequences {
            if !ids.contains(id.as_str()) {
                return Err(CoreError::validation("Sequence references a missing clip"));
            }
            sequence.validate(self.duration_ms)?;
        }
        Ok(())
    }
}
