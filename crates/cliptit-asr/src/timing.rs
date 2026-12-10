use crate::AsrError;
use crate::artifact::{TranscriptSpan, TranscriptWord};
use crate::audio::TARGET_SAMPLE_RATE;
use crate::model_family::TimestampLevel;

/// Raw model-native word row relative to a single chunk (`0..chunk_duration_ms`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawWord {
    pub t0_ms: i64,
    pub t1_ms: i64,
    pub seg_index: i32,
    pub text: String,
}

/// Raw model-native segment row relative to a single chunk (`0..chunk_duration_ms`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawSegment {
    pub t0_ms: i64,
    pub t1_ms: i64,
    pub first_word: i32,
    pub n_words: i32,
    pub text: String,
}

/// Raw chunk output returned by an `AsrBackend`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RawChunkTranscript {
    pub text: String,
    pub language: Option<String>,
    pub timestamp_level: TimestampLevel,
    pub segments: Vec<RawSegment>,
    pub words: Vec<RawWord>,
}

/// Stateful monotonic timeline projector shared across sequential chunks of one source.
#[derive(Debug, Default)]
pub struct TimelineProjector {
    next_span_index: u64,
    last_span_start_ms: u64,
}

impl TimelineProjector {
    pub fn new() -> Self {
        Self::default()
    }

    /// Projects one chunk's native word and segment timings onto the source timeline using the
    /// exact cumulative 16 kHz sample offset `chunk_start_sample`.
    ///
    /// Guarantees:
    /// - Never fabricates word timings: if `raw.text` is non-empty without native words, returns
    ///   `Err(AsrError::MissingWordTimestamps)`.
    /// - Clamps every local timestamp to `[0, chunk_duration_ms]` before adding `chunk_start_ms`,
    ///   so inference padding can never push timings past the chunk's real audio.
    /// - Preserves zero-width native subwords while ensuring each enclosing `TranscriptSpan`
    ///   satisfies `cliptit-core`'s half-open invariant `start_ms < end_ms <= chunk_end_ms`.
    pub fn project_chunk(
        &mut self,
        chunk_start_sample: u64,
        chunk_sample_count: usize,
        raw: &RawChunkTranscript,
    ) -> Result<Vec<TranscriptSpan>, AsrError> {
        if chunk_sample_count == 0 {
            return Ok(Vec::new());
        }

        let trimmed_text = raw.text.trim();
        let has_non_empty_words = raw.words.iter().any(|word| !word.text.trim().is_empty());

        if trimmed_text.is_empty() && !has_non_empty_words {
            return Ok(Vec::new());
        }

        if !TimestampLevel::Word.supported_by(raw.timestamp_level) {
            return Err(AsrError::MissingWordTimestamps(format!(
                "chunk at sample {chunk_start_sample} returned timestamp level '{}' instead of 'word'",
                raw.timestamp_level.as_str()
            )));
        }

        if !has_non_empty_words {
            return Err(AsrError::MissingWordTimestamps(format!(
                "chunk at sample {chunk_start_sample} returned text without any native word timestamps"
            )));
        }

        let (chunk_start_ms, chunk_end_ms) =
            chunk_bounds_ms(chunk_start_sample, chunk_sample_count);
        let chunk_local_duration_ms = chunk_end_ms.saturating_sub(chunk_start_ms);

        let grouped = group_words_into_segments(raw)?;
        let mut projected_spans = Vec::with_capacity(grouped.len());

        for group in grouped {
            let mut words = Vec::with_capacity(group.words.len());
            let mut word_cursor_ms = chunk_start_ms.max(self.last_span_start_ms);

            for raw_word in group.words {
                let text = raw_word.text.trim();
                if text.is_empty() {
                    continue;
                }
                let (local_start, local_end) =
                    clamp_local_interval(raw_word.t0_ms, raw_word.t1_ms, chunk_local_duration_ms);
                let abs_start = chunk_start_ms.saturating_add(local_start).min(chunk_end_ms);
                let abs_end = chunk_start_ms.saturating_add(local_end).min(chunk_end_ms);
                if abs_start < word_cursor_ms {
                    return Err(AsrError::ArtifactValidation(
                        "Native word starts run backwards; refusing to rewrite their timestamps"
                            .into(),
                    ));
                }
                word_cursor_ms = abs_start;
                words.push(TranscriptWord {
                    text: text.to_owned(),
                    start_ms: abs_start,
                    end_ms: abs_end,
                });
            }

            if words.is_empty() {
                continue;
            }

            let first_word_start = words.first().map_or(chunk_start_ms, |w| w.start_ms);
            let last_word_end = words
                .iter()
                .map(|word| word.end_ms)
                .max()
                .unwrap_or(chunk_end_ms);

            let (mut span_start, mut span_end) = match (group.seg_t0_ms, group.seg_t1_ms) {
                (Some(t0), Some(t1)) => {
                    let (local_s, local_e) = clamp_local_interval(t0, t1, chunk_local_duration_ms);
                    let s = chunk_start_ms.saturating_add(local_s).min(chunk_end_ms);
                    let e = chunk_start_ms.saturating_add(local_e).min(chunk_end_ms);
                    (s, e)
                }
                _ => (first_word_start, last_word_end),
            };

            // Keep span ordered monotonically and enclosing all of its native words.
            let min_allowed_start = chunk_start_ms.max(self.last_span_start_ms);
            span_start = span_start.max(min_allowed_start).min(first_word_start);
            span_end = span_end.max(last_word_end).min(chunk_end_ms);

            // `cliptit-core` requires half-open spans `start_ms < end_ms <= duration_ms`
            // while permitting zero-width subwords inside the span. Adjust only the
            // enclosing span container by 1 ms when all words collapse to a single instant,
            // never altering the native word timestamps themselves.
            if span_start >= span_end {
                if span_end < chunk_end_ms {
                    span_end = span_start.saturating_add(1).min(chunk_end_ms);
                } else if span_start > min_allowed_start
                    || (span_start > 0 && span_start.saturating_sub(1) >= self.last_span_start_ms)
                {
                    span_start = span_end.saturating_sub(1);
                } else {
                    // Unreachable for any non-empty audio chunk because chunk_end_ms > chunk_start_ms.
                    return Err(AsrError::ArtifactValidation(format!(
                        "unable to form non-empty half-open span inside [{chunk_start_ms}, {chunk_end_ms})"
                    )));
                }
            }

            let span_text = if group.text.trim().is_empty() {
                join_word_texts(&words)
            } else {
                group.text.trim().to_owned()
            };

            self.next_span_index += 1;
            self.last_span_start_ms = span_start;

            projected_spans.push(TranscriptSpan {
                id: format!("seg-{:06}", self.next_span_index),
                start_ms: span_start,
                end_ms: span_end,
                text: span_text,
                words,
            });
        }

        Ok(projected_spans)
    }
}

struct SegmentGroup<'a> {
    seg_t0_ms: Option<i64>,
    seg_t1_ms: Option<i64>,
    text: &'a str,
    words: Vec<&'a RawWord>,
}

fn group_words_into_segments<'a>(
    raw: &'a RawChunkTranscript,
) -> Result<Vec<SegmentGroup<'a>>, AsrError> {
    if raw.segments.is_empty() {
        return Ok(vec![SegmentGroup {
            seg_t0_ms: None,
            seg_t1_ms: None,
            text: raw.text.as_str(),
            words: raw.words.iter().collect(),
        }]);
    }

    let mut claimed = vec![false; raw.words.len()];
    let mut groups = Vec::with_capacity(raw.segments.len() + 1);

    for (seg_idx, segment) in raw.segments.iter().enumerate() {
        let mut seg_words = Vec::new();
        if segment.first_word >= 0 && segment.n_words > 0 {
            let start = segment.first_word as usize;
            let end = start
                .saturating_add(segment.n_words as usize)
                .min(raw.words.len());
            if start < end {
                for word_idx in start..end {
                    claimed[word_idx] = true;
                    seg_words.push(&raw.words[word_idx]);
                }
            }
        }
        if seg_words.is_empty() {
            for (word_idx, word) in raw.words.iter().enumerate() {
                if !claimed[word_idx] && word.seg_index == seg_idx as i32 {
                    claimed[word_idx] = true;
                    seg_words.push(word);
                }
            }
        }
        if seg_words.is_empty() && !segment.text.trim().is_empty() {
            return Err(AsrError::MissingWordTimestamps(format!(
                "Nonempty segment {seg_idx} has no native word timestamps"
            )));
        }
        if !seg_words.is_empty() {
            groups.push(SegmentGroup {
                seg_t0_ms: Some(segment.t0_ms),
                seg_t1_ms: Some(segment.t1_ms),
                text: segment.text.as_str(),
                words: seg_words,
            });
        }
    }

    let orphan_words: Vec<&RawWord> = raw
        .words
        .iter()
        .enumerate()
        .filter_map(|(idx, word)| (!claimed[idx]).then_some(word))
        .collect();

    if !orphan_words.is_empty() {
        groups.push(SegmentGroup {
            seg_t0_ms: None,
            seg_t1_ms: None,
            text: if groups.is_empty() {
                raw.text.as_str()
            } else {
                ""
            },
            words: orphan_words,
        });
    }

    Ok(groups)
}

fn join_word_texts(words: &[TranscriptWord]) -> String {
    let mut out = String::new();
    for (idx, word) in words.iter().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        out.push_str(&word.text);
    }
    out
}

/// Converts an exact cumulative 16 kHz sample index to whole milliseconds (floor),
/// using 128-bit arithmetic so 24+ hour sources never overflow or drift.
pub const fn samples_to_ms_floor(samples: u64) -> u64 {
    ((samples as u128 * 1_000) / (TARGET_SAMPLE_RATE as u128)) as u64
}

/// Converts an exact cumulative 16 kHz sample count to whole milliseconds (ceiling),
/// guaranteeing any non-empty audio has `duration_ms >= 1`.
pub const fn samples_to_ms_ceil(samples: u64) -> u64 {
    (samples as u128 * 1_000).div_ceil(TARGET_SAMPLE_RATE as u128) as u64
}

/// Computes `[chunk_start_ms, chunk_end_ms]` for a chunk starting at `start_sample`
/// with `sample_count` samples at 16 kHz.
pub const fn chunk_bounds_ms(start_sample: u64, sample_count: usize) -> (u64, u64) {
    let start_ms = samples_to_ms_floor(start_sample);
    if sample_count == 0 {
        return (start_ms, start_ms);
    }
    let end_sample = start_sample.saturating_add(sample_count as u64);
    let end_ms = samples_to_ms_ceil(end_sample);
    if end_ms <= start_ms {
        (start_ms, start_ms.saturating_add(1))
    } else {
        (start_ms, end_ms)
    }
}

/// Clamps a chunk-local `[t0_ms, t1_ms]` interval to `[0, chunk_local_duration_ms]`
/// with `start <= end`.
pub fn clamp_local_interval(t0_ms: i64, t1_ms: i64, chunk_local_duration_ms: u64) -> (u64, u64) {
    let start = if t0_ms <= 0 {
        0
    } else {
        (t0_ms as u64).min(chunk_local_duration_ms)
    };
    let end = if t1_ms <= 0 {
        start
    } else {
        (t1_ms as u64).clamp(start, chunk_local_duration_ms)
    };
    (start, end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifact::{
        HELPER_FORMAT_VERSION, HelperArtifact, Provenance, TRANSCRIPT_ARTIFACT_KIND,
        TranscriptArtifactData, validate_artifact,
    };

    #[test]
    fn sample_to_ms_arithmetic_has_zero_drift_over_24_hours() {
        // 24 hours at 16 kHz = 1,382,400,000 samples = 86,400,000 ms.
        let samples_24h = 24_u64 * 3_600 * 16_000;
        assert_eq!(samples_to_ms_floor(samples_24h), 86_400_000);
        assert_eq!(samples_to_ms_ceil(samples_24h), 86_400_000);

        // Non-multiple-of-16 sample chunks never drift across 1,000 chunks.
        let mut cursor = 0_u64;
        for _ in 0..1_000 {
            cursor += 10_005; // 625.3125 ms
        }
        assert_eq!(cursor, 10_005_000);
        assert_eq!(samples_to_ms_floor(cursor), 625_312);
        assert_eq!(samples_to_ms_ceil(cursor), 625_313);
    }

    #[test]
    fn clamps_padded_word_timestamps_to_real_chunk_duration() {
        let mut projector = TimelineProjector::new();
        // Real chunk: starts at 30,000 ms (480,000 samples), length 500 ms (8,000 samples).
        // Inference padded it to 1,500 ms + 400 ms trailing silence and emitted a word ending at 1,850 ms.
        let raw = RawChunkTranscript {
            text: "hello world".to_owned(),
            language: Some("en".to_owned()),
            timestamp_level: TimestampLevel::Word,
            segments: vec![RawSegment {
                t0_ms: -20,
                t1_ms: 1_900,
                first_word: 0,
                n_words: 2,
                text: "hello world".to_owned(),
            }],
            words: vec![
                RawWord {
                    t0_ms: -15,
                    t1_ms: 240,
                    seg_index: 0,
                    text: "hello".to_owned(),
                },
                RawWord {
                    t0_ms: 260,
                    t1_ms: 1_850,
                    seg_index: 0,
                    text: "world".to_owned(),
                },
            ],
        };

        let spans = projector.project_chunk(480_000, 8_000, &raw).unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].start_ms, 30_000);
        assert_eq!(spans[0].end_ms, 30_500);
        assert_eq!(spans[0].words[0].start_ms, 30_000);
        assert_eq!(spans[0].words[0].end_ms, 30_240);
        assert_eq!(spans[0].words[1].start_ms, 30_260);
        assert_eq!(spans[0].words[1].end_ms, 30_500);
    }

    #[test]
    fn retains_zero_width_native_words_while_keeping_half_open_spans() {
        let mut projector = TimelineProjector::new();
        let raw = RawChunkTranscript {
            text: "ok".to_owned(),
            language: Some("en".to_owned()),
            timestamp_level: TimestampLevel::Word,
            segments: vec![RawSegment {
                t0_ms: 500,
                t1_ms: 500,
                first_word: 0,
                n_words: 1,
                text: "ok".to_owned(),
            }],
            words: vec![RawWord {
                t0_ms: 500,
                t1_ms: 500,
                seg_index: 0,
                text: "ok".to_owned(),
            }],
        };

        // Chunk covers [0, 500] ms (8,000 samples).
        let spans = projector.project_chunk(0, 8_000, &raw).unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].start_ms, 499);
        assert_eq!(spans[0].end_ms, 500);
        // Word keeps its exact native zero-width timing [500, 500].
        assert_eq!(spans[0].words[0].start_ms, 500);
        assert_eq!(spans[0].words[0].end_ms, 500);

        let artifact = HelperArtifact {
            format_version: HELPER_FORMAT_VERSION,
            kind: TRANSCRIPT_ARTIFACT_KIND.to_owned(),
            source_id: "src-1".to_owned(),
            data: TranscriptArtifactData {
                spans,
                provenance: Provenance {
                    model_id: "parakeet-tdt-0.6b-v3".to_owned(),
                    revision: None,
                    runtime: "transcribe-cpp/0.6.0 (cpu)".to_owned(),
                    language: Some("en".to_owned()),
                    timestamp_granularity: "word".to_owned(),
                    generation_parameters: serde_json::json!({}),
                },
            },
        };
        validate_artifact(&artifact, 500).unwrap();
    }

    #[test]
    fn refuses_text_without_native_word_timestamps() {
        let mut projector = TimelineProjector::new();
        let segment_only = RawChunkTranscript {
            text: "never fabricate words".to_owned(),
            language: Some("en".to_owned()),
            timestamp_level: TimestampLevel::Segment,
            segments: vec![RawSegment {
                t0_ms: 0,
                t1_ms: 1_000,
                first_word: 0,
                n_words: 0,
                text: "never fabricate words".to_owned(),
            }],
            words: Vec::new(),
        };

        let err = projector
            .project_chunk(0, 16_000, &segment_only)
            .unwrap_err();
        assert!(matches!(err, AsrError::MissingWordTimestamps(_)));

        let empty_words = RawChunkTranscript {
            text: "still no words".to_owned(),
            language: Some("en".to_owned()),
            timestamp_level: TimestampLevel::Word,
            segments: Vec::new(),
            words: Vec::new(),
        };
        let err = projector
            .project_chunk(0, 16_000, &empty_words)
            .unwrap_err();
        assert!(matches!(err, AsrError::MissingWordTimestamps(_)));
    }

    #[test]
    fn handles_multi_chunk_offsets_and_silent_gaps_without_drift() {
        let mut projector = TimelineProjector::new();
        // Chunk 0: 0..30s (0..480,000 samples)
        let chunk0 = RawChunkTranscript {
            text: "first chunk".to_owned(),
            language: Some("en".to_owned()),
            timestamp_level: TimestampLevel::Word,
            segments: vec![RawSegment {
                t0_ms: 100,
                t1_ms: 900,
                first_word: 0,
                n_words: 2,
                text: "first chunk".to_owned(),
            }],
            words: vec![
                RawWord {
                    t0_ms: 100,
                    t1_ms: 450,
                    seg_index: 0,
                    text: "first".to_owned(),
                },
                RawWord {
                    t0_ms: 480,
                    t1_ms: 900,
                    seg_index: 0,
                    text: "chunk".to_owned(),
                },
            ],
        };
        // Chunk 1: 30..60s (480,000..960,000 samples) -> silent
        let chunk1 = RawChunkTranscript::default();
        // Chunk 2: 60..85s (960,000..1,360,000 samples)
        let chunk2 = RawChunkTranscript {
            text: "after silence".to_owned(),
            language: Some("en".to_owned()),
            timestamp_level: TimestampLevel::Word,
            segments: vec![RawSegment {
                t0_ms: 250,
                t1_ms: 1_200,
                first_word: 0,
                n_words: 2,
                text: "after silence".to_owned(),
            }],
            words: vec![
                RawWord {
                    t0_ms: 250,
                    t1_ms: 600,
                    seg_index: 0,
                    text: "after".to_owned(),
                },
                RawWord {
                    t0_ms: 610,
                    t1_ms: 1_200,
                    seg_index: 0,
                    text: "silence".to_owned(),
                },
            ],
        };

        let mut all = Vec::new();
        all.extend(projector.project_chunk(0, 480_000, &chunk0).unwrap());
        all.extend(projector.project_chunk(480_000, 480_000, &chunk1).unwrap());
        all.extend(projector.project_chunk(960_000, 400_000, &chunk2).unwrap());

        assert_eq!(all.len(), 2);
        assert_eq!(all[0].id, "seg-000001");
        assert_eq!(all[0].start_ms, 100);
        assert_eq!(all[0].end_ms, 900);
        assert_eq!(all[1].id, "seg-000002");
        assert_eq!(all[1].start_ms, 60_250);
        assert_eq!(all[1].end_ms, 61_200);
        assert_eq!(all[1].words[0].start_ms, 60_250);
        assert_eq!(all[1].words[1].end_ms, 61_200);
    }

    #[test]
    fn preserves_overlapping_native_words_without_rewriting_times() {
        let mut projector = TimelineProjector::new();
        let raw = RawChunkTranscript {
            text: "one two".to_owned(),
            language: Some("en".to_owned()),
            timestamp_level: TimestampLevel::Word,
            segments: vec![RawSegment {
                t0_ms: 100,
                t1_ms: 500,
                first_word: 0,
                n_words: 2,
                text: "one two".to_owned(),
            }],
            words: vec![
                RawWord {
                    t0_ms: 100,
                    t1_ms: 320,
                    seg_index: 0,
                    text: "one".to_owned(),
                },
                RawWord {
                    t0_ms: 300, // overlaps by 20 ms
                    t1_ms: 500,
                    seg_index: 0,
                    text: "two".to_owned(),
                },
            ],
        };

        let spans = projector.project_chunk(0, 16_000, &raw).unwrap();
        assert_eq!(spans[0].words[0].end_ms, 320);
        assert_eq!(spans[0].words[1].start_ms, 300);
    }

    #[test]
    fn mixed_timed_and_untimed_segments_fail_without_losing_text() {
        let raw = RawChunkTranscript {
            text: "kept lost".into(),
            timestamp_level: TimestampLevel::Word,
            segments: vec![
                RawSegment {
                    t0_ms: 0,
                    t1_ms: 400,
                    first_word: 0,
                    n_words: 1,
                    text: "kept".into(),
                },
                RawSegment {
                    t0_ms: 500,
                    t1_ms: 900,
                    first_word: 1,
                    n_words: 0,
                    text: "lost".into(),
                },
            ],
            words: vec![RawWord {
                t0_ms: 0,
                t1_ms: 400,
                seg_index: 0,
                text: "kept".into(),
            }],
            ..RawChunkTranscript::default()
        };
        assert!(matches!(
            TimelineProjector::new().project_chunk(0, 16_000, &raw),
            Err(AsrError::MissingWordTimestamps(_))
        ));
    }
}
