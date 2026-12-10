use crate::{CoreError, ErrorCode};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

pub const PROJECT_FORMAT_VERSION: u32 = 1;
pub const MAX_PROJECT_BYTES: u64 = 256 * 1_024 * 1_024;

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

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Marker {
    pub id: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub label: String,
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

/// Count messages and distinct stable author IDs in half-open source buckets.
pub fn chat_buckets(
    project: &Project,
    bucket_ms: u64,
    delay_ms: i64,
) -> Result<Vec<ChatBucket>, CoreError> {
    if bucket_ms == 0 {
        return Err(CoreError::validation("bucket_ms must be greater than zero"));
    }
    let count = project.duration_ms.div_ceil(bucket_ms);
    if count > 1_000_000 {
        return Err(CoreError::validation(
            "The bucket request exceeds 1000000 buckets",
        ));
    }
    let mut authors: Vec<HashSet<&str>> = (0..count).map(|_| HashSet::new()).collect();
    let mut buckets: Vec<ChatBucket> = (0..count)
        .map(|index| ChatBucket {
            start_ms: index * bucket_ms,
            end_ms: index
                .saturating_add(1)
                .saturating_mul(bucket_ms)
                .min(project.duration_ms),
            message_count: 0,
            unique_authors: 0,
        })
        .collect();
    for message in &project.chat {
        let index = adjusted_chat_time(message.time_ms, delay_ms, project.duration_ms) / bucket_ms;
        if let Some(bucket) = buckets.get_mut(index as usize) {
            bucket.message_count += 1;
            authors[index as usize].insert(message.author_key());
        }
    }
    for (bucket, distinct) in buckets.iter_mut().zip(authors) {
        bucket.unique_authors = distinct.len();
    }
    Ok(buckets)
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
            validate_range(marker.start_ms, marker.end_ms, self.duration_ms, "Marker")?;
            if marker.label.trim().is_empty() {
                return Err(CoreError::validation("Marker labels must not be empty"));
            }
        }
        Ok(())
    }
}
