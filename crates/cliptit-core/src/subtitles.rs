//! Subtitle cues on the edit timeline.
//!
//! Cue and word times are integer milliseconds on the sequence (edit)
//! timeline, not the source timeline. Generation maps transcript word
//! timestamps through the segments of one sequence track. A word keeps its
//! model timestamps, translated to the timeline and clipped only at cuts.
//! Cues are sorted, do not overlap, and use half-open `[start_ms, end_ms)`
//! ranges.

use crate::SubtitleStyle;
use crate::edit::{Sequence, TRACKS};
use crate::error::{CoreError, ErrorCode};
use crate::model::{TranscriptSpan, random_id};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

/// Maximum number of cues in one subtitle track.
pub const MAX_SUBTITLE_CUES: usize = 20_000;
/// Maximum cue text length in bytes.
pub const MAX_SUBTITLE_TEXT_BYTES: usize = 1_000;
/// Maximum number of timed words in one cue.
pub const MAX_SUBTITLE_CUE_WORDS: usize = 200;
/// Maximum caption word length in bytes.
pub const MAX_SUBTITLE_WORD_BYTES: usize = 256;
/// Maximum cue ID length in bytes.
pub const MAX_SUBTITLE_ID_LEN: usize = 64;
/// Upper bound for the `max_words` generation parameter.
pub const MAX_SUBTITLE_GENERATE_WORDS: usize = 50;
/// Upper bound for the `pause_ms` generation parameter.
pub const MAX_SUBTITLE_PAUSE_MS: u64 = 60_000;

/// Generated cues break before they exceed this many characters.
const GENERATED_MAX_CHARS: usize = 84;
// A packed cue fits the byte limit even with four-byte UTF-8 characters.
// A longer indivisible word or overlap group gets its own cue.
const _: () = assert!(GENERATED_MAX_CHARS * 4 <= MAX_SUBTITLE_TEXT_BYTES);
/// Generated cues break before they exceed this duration.
const GENERATED_MAX_CUE_MS: u64 = 7_000;
/// Generated cues stay on screen at least this long when there is room.
const GENERATED_MIN_CUE_MS: u64 = 500;
/// Tokens longer than this many characters are split into chunks. This
/// gives text without spaces (for example Chinese or Japanese) split points.
const CHUNK_CHARS: usize = 24;

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SubtitleTrack {
    pub cues: Vec<SubtitleCue>,
    pub style: SubtitleStyle,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SubtitleCue {
    pub id: String,
    /// Sequence timeline start (inclusive).
    pub start_ms: u64,
    /// Sequence timeline end (exclusive).
    pub end_ms: u64,
    pub text: String,
    /// Word timings on the sequence timeline, in text order.
    #[serde(default)]
    pub words: Vec<CaptionWord>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CaptionWord {
    pub text: String,
    /// Sequence timeline start. Equal to `end_ms` for a zero-width word.
    pub start_ms: u64,
    pub end_ms: u64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum SubtitleAction {
    /// Replace all cues with cues built from the transcript speech under the
    /// segments of one track.
    Generate {
        track: usize,
        max_words: usize,
        pause_ms: u64,
        #[serde(default)]
        keep_punctuation: bool,
    },
    /// Redistribute two adjacent cues in one undo step. Count words from the
    /// beginning of the left cue, across both cues.
    MoveBoundary {
        id: String,
        next_id: String,
        after_word: usize,
    },
    /// Merge a cue with the next (`next = true`) or previous cue. The merged
    /// cue keeps `id`.
    Merge {
        id: String,
        next: bool,
    },
    /// Split a cue after `after_word` words (1-based count).
    Split {
        id: String,
        after_word: usize,
    },
    Update {
        id: String,
        text: String,
        start_ms: u64,
        end_ms: u64,
    },
    Delete {
        id: String,
    },
    SetStyle {
        style: SubtitleStyle,
    },
    Add {
        start_ms: u64,
        end_ms: u64,
        text: String,
    },
}

impl SubtitleTrack {
    /// Copy the CC lane intersecting a sequence selection. Translate both
    /// words and display bounds without touching the source transcript.
    pub(crate) fn window(&self, start: u64, end: u64) -> Self {
        let mut cues = Vec::new();
        for cue in &self.cues {
            if start >= end || cue.end_ms <= start || cue.start_ms >= end {
                continue;
            }
            let mut part = cue.clone();
            part.start_ms = cue.start_ms.max(start) - start;
            part.end_ms = cue.end_ms.min(end) - start;
            let mut retained = Vec::new();
            let mut index = 0;
            part.words.retain_mut(|word| {
                let i = index;
                index += 1;
                if word.start_ms >= end
                    || word.end_ms < start
                    || (word.end_ms == start && word.start_ms < start)
                {
                    return false;
                }
                retained.push(i);
                word.start_ms = word.start_ms.max(start) - start;
                word.end_ms = word.end_ms.min(end) - start;
                true
            });
            // Only trim display text when we can identify its original
            // word boundaries. Otherwise keep the validated text intact.
            if !part.words.is_empty()
                && part.words.len() != cue.words.len()
                && let Some(offsets) = locate(&cue.text, &cue.words)
            {
                // Preserve original separators even across unbroken tokens.
                let mut text = String::new();
                for i in retained {
                    let from = if i == 0 { 0 } else { offsets[i - 1] };
                    text.push_str(&cue.text[from..offsets[i]]);
                }
                part.text = text.trim().to_owned();
            }
            cues.push(part);
        }
        Self {
            style: self.style.clone(),
            cues,
        }
    }

    /// True when the track has no cues and the default style. Use it to skip
    /// serialization.
    pub fn is_default(&self) -> bool {
        self.cues.is_empty() && self.style == SubtitleStyle::default()
    }

    /// Check the style and all cues against the sequence duration.
    pub fn validate(&self, duration_ms: u64) -> Result<(), CoreError> {
        self.style.validate()?;
        if self.cues.len() > MAX_SUBTITLE_CUES {
            return Err(CoreError::validation(format!(
                "A subtitle track can have at most {MAX_SUBTITLE_CUES} cues"
            )));
        }
        let mut ids = HashSet::with_capacity(self.cues.len());
        let mut previous_end: Option<u64> = None;
        for cue in &self.cues {
            cue.validate(duration_ms)?;
            if !ids.insert(cue.id.as_str()) {
                return Err(CoreError::validation("Subtitle cue IDs must be unique"));
            }
            if previous_end.is_some_and(|end| cue.start_ms < end) {
                return Err(CoreError::new(
                    ErrorCode::Conflict,
                    "Subtitle cues must be in time order and must not overlap",
                ));
            }
            previous_end = Some(cue.end_ms);
        }
        Ok(())
    }

    /// The cue shown at a sequence time. Ranges are half-open, so a cue that
    /// ends at `at_ms` is not active. Cues must be sorted (see `validate`).
    pub fn active(&self, at_ms: u64) -> Option<&SubtitleCue> {
        let index = self.cues.partition_point(|cue| cue.start_ms <= at_ms);
        let cue = self.cues.get(index.checked_sub(1)?)?;
        (at_ms < cue.end_ms).then_some(cue)
    }

    /// Apply one action and return the validated result. `self` and the
    /// transcript are not changed, so a failed action leaves no partial edit.
    pub fn edited(
        &self,
        action: SubtitleAction,
        sequence: &Sequence,
        transcript: &[TranscriptSpan],
    ) -> Result<Self, CoreError> {
        let mut next = self.clone();
        match action {
            SubtitleAction::Generate {
                track,
                max_words,
                pause_ms,
                keep_punctuation,
            } => {
                next.cues = generate(
                    sequence,
                    transcript,
                    track,
                    max_words,
                    pause_ms,
                    keep_punctuation,
                )?;
            }
            SubtitleAction::MoveBoundary {
                id,
                next_id,
                after_word,
            } => {
                let index = next.index(&id)?;
                let Some([left, right]) = next.cues.get_mut(index..index + 2) else {
                    return Err(CoreError::validation("No following subtitle"));
                };
                if right.id != next_id {
                    return Err(CoreError::new(
                        ErrorCode::Conflict,
                        "These subtitles are no longer adjacent",
                    ));
                }
                left.ensure_words();
                right.ensure_words();
                let count = left.words.len();
                if after_word != count {
                    let (donor, cut) = if after_word < count {
                        (&*left, after_word)
                    } else {
                        (&*right, after_word - count)
                    };
                    if !donor.split_points().any(|(n, _)| n == cut) {
                        return Err(CoreError::validation(
                            "Choose a boundary between non-overlapping words",
                        ));
                    }
                    if locate(&donor.text, &donor.words).is_none() {
                        return Err(CoreError::validation(
                            "Correct the subtitle text before moving this split",
                        ));
                    }
                    if after_word < count {
                        let mut moved = left.split(cut, next_id)?;
                        std::mem::swap(right, &mut moved);
                        right.append(moved);
                    } else {
                        let rest = right.split(cut, next_id)?;
                        left.append(std::mem::replace(right, rest));
                    }
                }
            }
            SubtitleAction::Merge { id, next: forward } => {
                let index = next.index(&id)?;
                let other = if forward {
                    Some(index + 1).filter(|other| *other < next.cues.len())
                } else {
                    index.checked_sub(1)
                };
                let Some(other) = other else {
                    return Err(CoreError::validation(if forward {
                        "There is no next subtitle cue to merge with"
                    } else {
                        "There is no previous subtitle cue to merge with"
                    }));
                };
                let (first, second) = (index.min(other), index.max(other));
                let second = next.cues.remove(second);
                let first = &mut next.cues[first];
                first.append(second);
                first.id = id;
            }
            SubtitleAction::Split { id, after_word } => {
                let index = next.index(&id)?;
                let right = next.cues[index].split(after_word, random_id()?)?;
                next.cues.insert(index + 1, right);
            }
            SubtitleAction::Update {
                id,
                text,
                start_ms,
                end_ms,
            } => {
                let index = next.index(&id)?;
                next.cues[index].update(&text, start_ms, end_ms)?;
                next.cues.sort_by_key(|cue| cue.start_ms);
            }
            SubtitleAction::Delete { id } => {
                let index = next.index(&id)?;
                next.cues.remove(index);
            }
            SubtitleAction::SetStyle { style } => next.style = style,
            SubtitleAction::Add {
                start_ms,
                end_ms,
                text,
            } => {
                let text = clean_text(&text)?;
                check_range(start_ms, end_ms)?;
                let cue = SubtitleCue {
                    id: random_id()?,
                    start_ms,
                    end_ms,
                    words: synthesize(&tokens(&text), start_ms, end_ms),
                    text,
                };
                let index = next
                    .cues
                    .partition_point(|other| other.start_ms <= start_ms);
                next.cues.insert(index, cue);
            }
        }
        next.validate(sequence.duration_ms())?;
        Ok(next)
    }

    fn index(&self, id: &str) -> Result<usize, CoreError> {
        self.cues
            .iter()
            .position(|cue| cue.id == id)
            .ok_or_else(|| CoreError::new(ErrorCode::NotFound, "Subtitle cue not found"))
    }
}

impl SubtitleCue {
    fn validate(&self, duration_ms: u64) -> Result<(), CoreError> {
        let id_valid = !self.id.is_empty()
            && self.id.len() <= MAX_SUBTITLE_ID_LEN
            && self
                .id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
        if !id_valid {
            return Err(CoreError::validation(format!(
                "Subtitle cue ID must be 1 to {MAX_SUBTITLE_ID_LEN} ASCII letters, digits, '-' or '_'"
            )));
        }
        check_range(self.start_ms, self.end_ms)?;
        if self.end_ms > duration_ms {
            return Err(CoreError::validation(
                "Subtitle cue must end inside the sequence",
            ));
        }
        if self.text.trim().is_empty() || self.text.len() > MAX_SUBTITLE_TEXT_BYTES {
            return Err(CoreError::validation(format!(
                "Subtitle text must have 1 to {MAX_SUBTITLE_TEXT_BYTES} bytes"
            )));
        }
        if self.text.chars().any(|ch| ch.is_control() && ch != '\n') {
            return Err(CoreError::validation(
                "Subtitle text must not contain control characters other than line breaks",
            ));
        }
        if self.words.len() > MAX_SUBTITLE_CUE_WORDS {
            return Err(CoreError::validation(format!(
                "A subtitle cue can have at most {MAX_SUBTITLE_CUE_WORDS} words"
            )));
        }
        let mut previous_start = self.start_ms;
        for word in &self.words {
            if word.text.trim().is_empty()
                || word.text.len() > MAX_SUBTITLE_WORD_BYTES
                || word.text.chars().any(char::is_control)
            {
                return Err(CoreError::validation(format!(
                    "Subtitle word text must have 1 to {MAX_SUBTITLE_WORD_BYTES} bytes and no control characters"
                )));
            }
            if word.start_ms > word.end_ms
                || word.start_ms < previous_start
                || word.end_ms > self.end_ms
            {
                return Err(CoreError::validation(
                    "Subtitle words must be in time order and inside their cue",
                ));
            }
            previous_start = word.start_ms;
        }
        Ok(())
    }

    /// Count on the left and timeline time of each lossless word cut.
    pub fn split_points(&self) -> impl Iterator<Item = (usize, u64)> + '_ {
        let mut end = self.start_ms;
        self.words
            .windows(2)
            .enumerate()
            .filter_map(move |(i, pair)| {
                end = end.max(pair[0].end_ms);
                let at = pair[1].start_ms;
                (at > pair[0].start_ms && at >= end && at < self.end_ms).then_some((i + 1, at))
            })
    }

    fn append(&mut self, mut other: Self) {
        self.ensure_words();
        other.ensure_words();
        self.text.push_str(separator(&self.text, &other.text));
        self.text.push_str(&other.text);
        self.end_ms = other.end_ms;
        self.words.extend(other.words);
    }

    /// Use the same timing estimates for timeline hit testing and editing.
    pub fn timed(&self) -> Cow<'_, Self> {
        if self.words.is_empty() {
            let mut cue = self.clone();
            cue.ensure_words();
            Cow::Owned(cue)
        } else {
            Cow::Borrowed(self)
        }
    }

    fn ensure_words(&mut self) {
        if self.words.is_empty() {
            self.words = synthesize(&tokens(&self.text), self.start_ms, self.end_ms);
        }
    }

    /// Keep the first `after_word` words here and return the rest as a new
    /// cue. Both parts keep their exact text.
    fn split(&mut self, after_word: usize, right_id: String) -> Result<SubtitleCue, CoreError> {
        self.ensure_words();
        let count = self.words.len();
        if after_word == 0 || after_word >= count {
            return Err(CoreError::validation(if count < 2 {
                "A subtitle cue needs at least two words to split".to_owned()
            } else {
                format!("Split after word 1 to {}", count - 1)
            }));
        }
        if self.end_ms - self.start_ms < 2 {
            return Err(CoreError::validation("Subtitle cue is too short to split"));
        }
        let boundary = self.words[after_word]
            .start_ms
            .clamp(self.start_ms + 1, self.end_ms - 1);
        let (left_text, right_text) = match locate(&self.text, &self.words) {
            Some(offsets) => {
                let at = offsets[after_word - 1];
                (
                    self.text[..at].trim_end().to_owned(),
                    self.text[at..].trim_start().to_owned(),
                )
            }
            None => (
                join(&self.words[..after_word]),
                join(&self.words[after_word..]),
            ),
        };
        let mut right_words = self.words.split_off(after_word);
        for word in &mut self.words {
            word.end_ms = word.end_ms.min(boundary);
            word.start_ms = word.start_ms.min(word.end_ms);
        }
        for word in &mut right_words {
            word.start_ms = word.start_ms.max(boundary);
            word.end_ms = word.end_ms.max(word.start_ms);
        }
        let right = SubtitleCue {
            id: right_id,
            start_ms: boundary,
            end_ms: self.end_ms,
            text: right_text,
            words: right_words,
        };
        self.end_ms = boundary;
        self.text = left_text;
        Ok(right)
    }

    /// Replace text and range. Model word timings survive when the words
    /// still match: unchanged text, or a correction with the same word
    /// count. A same-length move shifts them. Otherwise the words are
    /// retimed evenly over the new range so a later split still works.
    fn update(&mut self, text: &str, start_ms: u64, end_ms: u64) -> Result<(), CoreError> {
        let text = clean_text(text)?;
        check_range(start_ms, end_ms)?;
        let new_tokens = tokens(&text);
        let texts: Option<Vec<String>> = if text == self.text && !self.words.is_empty() {
            Some(self.words.iter().map(|word| word.text.clone()).collect())
        } else if new_tokens.len() == self.words.len() {
            Some(new_tokens.iter().map(|token| (*token).to_owned()).collect())
        } else {
            None
        };
        let shifted = end_ms - start_ms == self.end_ms - self.start_ms;
        let inside = self
            .words
            .iter()
            .all(|word| (start_ms..=end_ms).contains(&midpoint(word.start_ms, word.end_ms)));
        self.words = match texts {
            Some(texts) if shifted => self
                .words
                .iter()
                .zip(texts)
                .map(|(word, text)| CaptionWord {
                    text,
                    start_ms: word.start_ms - self.start_ms + start_ms,
                    end_ms: word.end_ms - self.start_ms + start_ms,
                })
                .collect(),
            Some(texts) if inside => self
                .words
                .iter()
                .zip(texts)
                .map(|(word, text)| CaptionWord {
                    text,
                    start_ms: word.start_ms.clamp(start_ms, end_ms),
                    end_ms: word.end_ms.clamp(start_ms, end_ms),
                })
                .collect(),
            _ => synthesize(&new_tokens, start_ms, end_ms),
        };
        self.text = text;
        self.start_ms = start_ms;
        self.end_ms = end_ms;
        Ok(())
    }
}

/// One transcript word on the source timeline, borrowed from the transcript.
#[derive(Clone, Copy)]
struct SourceWord<'a> {
    suffix: &'a str,
    span: usize,
    ordinal: usize,
    text: &'a str,
    start: u64,
    end: u64,
}

impl SourceWord<'_> {
    fn mid(&self) -> u64 {
        midpoint(self.start, self.end)
    }
}

/// One word mapped onto the sequence timeline.
#[derive(Clone)]
struct Mapped<'a> {
    ordinal: usize,
    text: &'a str,
    start: u64,
    end: u64,
    /// Index into the sorted lane segments.
    segment: usize,
    suffix: Cow<'a, str>,
}

fn generate(
    sequence: &Sequence,
    transcript: &[TranscriptSpan],
    track: usize,
    max_words: usize,
    pause_ms: u64,
    keep_punctuation: bool,
) -> Result<Vec<SubtitleCue>, CoreError> {
    if track >= TRACKS {
        return Err(CoreError::validation(format!(
            "Subtitle track must be below {TRACKS}"
        )));
    }
    if !(1..=MAX_SUBTITLE_GENERATE_WORDS).contains(&max_words) {
        return Err(CoreError::validation(format!(
            "Words per subtitle must be 1 to {MAX_SUBTITLE_GENERATE_WORDS}"
        )));
    }
    if pause_ms > MAX_SUBTITLE_PAUSE_MS {
        return Err(CoreError::validation(format!(
            "Subtitle pause must be at most {MAX_SUBTITLE_PAUSE_MS} ms"
        )));
    }
    let mut lane: Vec<_> = sequence
        .segments
        .iter()
        .filter(|segment| segment.track == track && segment.end_ms > segment.start_ms)
        .map(|x| (x.at_ms, x.start_ms, x.end_ms))
        .collect();
    lane.sort_by_key(|segment| segment.0);
    // A blade cut with continuous source time must not trim a spoken word.
    let mut runs: Vec<(u64, u64, u64)> = Vec::new();
    for (at, start, end) in lane {
        if let Some((base, first, last)) = runs.last_mut()
            && *last == start
            && *base + (*last - *first) == at
        {
            *last = end;
        } else {
            runs.push((at, start, end));
        }
    }
    let words = source_words(transcript);

    // A word belongs to the segment that contains its midpoint. Words are
    // sorted by midpoint, so each segment is one binary-searched slice. A
    // segment repeated on the timeline repeats its words.
    // Bound scratch storage even when a dense passage repeats thousands of times.
    let mut groups: Vec<Vec<Mapped>> = Vec::new();
    let mut mapped: Vec<Mapped> = Vec::new();
    for (index, &(at, source_in, source_out)) in runs.iter().enumerate() {
        let first = words.partition_point(|word| word.mid() < source_in);
        let last = words.partition_point(|word| word.mid() < source_out);
        if first == last {
            continue;
        }
        if last - first > MAX_SUBTITLE_CUES * MAX_SUBTITLE_CUE_WORDS {
            return Err(CoreError::validation(
                "Too many transcript words. Select a shorter clip.",
            ));
        }
        mapped.clear();
        mapped.extend(words[first..last].iter().map(|word| Mapped {
            ordinal: word.ordinal,
            text: word.text,
            start: at + (word.start.max(source_in) - source_in),
            end: at + (word.end.min(source_out) - source_in),
            segment: index,
            suffix: Cow::Borrowed(word.suffix),
        }));
        mapped.sort_unstable_by_key(|word| (word.start, word.ordinal));
        // Some recognizers emit punctuation as its own timed token. Attach it
        // before counting words, so even One word never creates a comma cue.
        let punctuation = |word: &Mapped<'_>| word.text.trim_matches([',', '.']).is_empty();
        mapped.dedup_by(|word, prior| {
            if !punctuation(word) {
                return false;
            }
            if !keep_punctuation {
                prior.suffix = Cow::Borrowed(word.text);
                return true;
            }
            let suffix = prior.suffix.to_mut();
            suffix.push_str(word.text);
            suffix.push_str(&word.suffix);
            true
        });
        if mapped.first().is_some_and(punctuation) {
            mapped.remove(0);
        }
        if mapped.is_empty() {
            continue;
        }
        if keep_punctuation
            && mapped
                .iter()
                .any(|w| w.text.len() + w.suffix.len() > MAX_SUBTITLE_TEXT_BYTES)
        {
            return Err(CoreError::validation(
                "A word with punctuation exceeds the subtitle text limit",
            ));
        }
        let mut current: Vec<Mapped> = Vec::new();
        let mut chars = 0;
        let mut last_end = 0;
        // A subtitle boundary must not truncate speech. Pack overlapping
        // words and tied starts together, moving the whole group to the next
        // cue when the current one has too little room.
        let mut remaining = mapped.as_slice();
        while let Some(word) = remaining.first() {
            let mut end = word.end;
            let mut n = 1;
            while let Some(next) = remaining.get(n) {
                if next.start > word.start && next.start >= end {
                    break;
                }
                end = end.max(next.end);
                n += 1;
            }
            if n > max_words {
                return Err(CoreError::validation(format!(
                    "{n} words share or overlap timestamps at {}. Increase the word limit to keep them together.",
                    crate::format_time(word.start)
                )));
            }
            let (group, rest) = remaining.split_at(n);
            remaining = rest;
            // Suffixes contain only ASCII commas and periods.
            let word_chars = group
                .iter()
                .map(|w| w.text.chars().count() + if keep_punctuation { w.suffix.len() } else { 0 })
                .sum::<usize>()
                + n
                - 1;
            if let (Some(first), Some(previous)) = (current.first(), current.last()) {
                let count = current.len();
                let split = count + n > max_words
                    || (pause_ms > 0 && word.start.saturating_sub(last_end) >= pause_ms)
                    || !previous.suffix.is_empty()
                    || trailing(previous.text) == Some(',')
                    || ends_sentence(previous.text)
                    || (ends_clause(previous.text) && count * 2 >= max_words)
                    || chars + 1 + word_chars > GENERATED_MAX_CHARS
                    || end.saturating_sub(first.start) > GENERATED_MAX_CUE_MS;
                if split {
                    groups.push(std::mem::take(&mut current));
                    chars = 0;
                }
            }
            if current.is_empty() && groups.len() >= MAX_SUBTITLE_CUES {
                return Err(CoreError::validation(format!(
                    "Generation would create more than {MAX_SUBTITLE_CUES} subtitle cues. Use more words per subtitle."
                )));
            }
            chars += word_chars + usize::from(!current.is_empty());
            last_end = end;
            current.extend_from_slice(group);
        }
        groups.push(current);
    }
    if groups.is_empty() {
        return Err(CoreError::validation(format!(
            "No transcript speech falls inside track {}",
            track + 1
        )));
    }
    let mut cues = Vec::with_capacity(groups.len());
    for (index, group) in groups.iter().enumerate() {
        let start = group[0].start;
        let next_start = groups.get(index + 1).map_or(u64::MAX, |next| next[0].start);
        let last = &group[group.len() - 1];
        let (at, source_in, source_out) = runs[last.segment];
        let segment_end = at + (source_out - source_in);
        let spoken_end = group.iter().map(|word| word.end).max().unwrap_or(start);
        let end = spoken_end.max(
            start
                .saturating_add(GENERATED_MIN_CUE_MS)
                .min(segment_end)
                .min(next_start),
        );
        // `start < segment_end` and `start < next_start` hold, so this keeps
        // the cue non-empty and inside the sequence.
        let end = end.max(start + 1);
        debug_assert!(end <= next_start);
        let mut words = Vec::with_capacity(group.len());
        let mut text = String::new();
        for word in group {
            let mut token = display_word(word, keep_punctuation);
            text.push_str(separator(&text, &token));
            text.push_str(&token);
            // The cue can hold punctuation beyond the timed token's byte
            // limit. Keep that suffix in the display text only.
            if token.len() > MAX_SUBTITLE_WORD_BYTES && keep_punctuation {
                token.truncate(word.text.len());
            }
            words.push(CaptionWord {
                text: token,
                start_ms: word.start,
                end_ms: word.end,
            });
        }
        cues.push(SubtitleCue {
            id: random_id()?,
            start_ms: start,
            end_ms: end,
            text,
            words,
        });
    }
    Ok(cues)
}

fn display_word(word: &Mapped<'_>, keep: bool) -> String {
    if keep {
        return format!("{}{}", word.text, word.suffix);
    }
    // Keep decimals, thousands separators, URLs and closing quotes.
    let base = word.text.trim_end_matches(CLOSERS);
    let mut text = base.trim_end_matches([',', '.']).to_owned();
    text.push_str(&word.text[base.len()..]);
    text
}

/// Flatten transcript words, sorted by midpoint. Spans without timed words
/// use their text, spread over the span range. Exact duplicates from
/// overlapping transcript chunks are removed.
fn source_words(transcript: &[TranscriptSpan]) -> Vec<SourceWord<'_>> {
    let mut words = Vec::new();
    for (span_idx, span) in transcript.iter().enumerate() {
        let before = words.len();
        // Some models put stops in the passage only. Borrow those tokens
        // only when the entire passage aligns, without guessing offsets.
        let aligned = span.text.split_whitespace().count() == span.words.len()
            && span
                .text
                .split_whitespace()
                .zip(&span.words)
                .all(|(token, word)| {
                    token
                        .strip_prefix(word.text.trim())
                        .is_some_and(|rest| rest.trim_matches([',', '.']).is_empty())
                });
        let mut passage = span.text.split_whitespace();
        for word in &span.words {
            let from = words.len();
            spread(
                &tokens(&word.text),
                word.start_ms,
                word.end_ms,
                span_idx,
                &mut words,
            );
            if aligned {
                let token = passage.next().unwrap();
                if let Some(last) = words[from..].last_mut() {
                    last.suffix = &token[word.text.trim().len()..];
                }
            }
        }
        if words.len() == before {
            spread(
                &tokens(&span.text),
                span.start_ms,
                span.end_ms,
                span_idx,
                &mut words,
            );
        }
    }
    words.sort_by_key(|word| (word.mid(), word.start, word.end));
    let mut previous = None;
    // The stable sort keeps transcript order for each exact time pair.
    // Retain the maximum repetition count across overlapping spans, so
    // a repeated utterance in one span survives an overlapping ASR chunk.
    let mut counts = HashMap::new();
    let mut positions = HashMap::new();
    let mut retained = 0;
    for i in 0..words.len() {
        let word = words[i];
        let times = (word.start, word.end);
        if previous != Some(times) {
            counts.clear();
            positions.clear();
            previous = Some(times);
        }
        let (span, count) = counts.entry(word.text).or_insert((word.span, 0usize));
        if *span != word.span {
            *span = word.span;
            *count = 0;
        }
        *count += 1;
        // Identity uses the model token and occurrence within this span.
        // Preserve passage punctuation even if only a later chunk has it.
        let index = *positions.entry((word.text, *count)).or_insert(retained);
        if index == retained {
            words[retained] = word;
            retained += 1;
        } else if word.suffix.len() > words[index].suffix.len() {
            words[index].suffix = word.suffix;
        }
    }
    words.truncate(retained);
    words
}

fn spread<'a>(
    tokens: &[&'a str],
    start: u64,
    end: u64,
    span: usize,
    out: &mut Vec<SourceWord<'a>>,
) {
    let end = end.max(start);
    for ((start, end), text) in weights(tokens, start, end).zip(tokens) {
        out.push(SourceWord {
            suffix: "",
            text,
            start,
            end,
            span,
            ordinal: out.len(),
        });
    }
}

/// Even retiming by character count over a range.
fn synthesize(tokens: &[&str], start: u64, end: u64) -> Vec<CaptionWord> {
    weights(tokens, start, end)
        .zip(tokens)
        .map(|((start_ms, end_ms), text)| CaptionWord {
            text: (*text).to_owned(),
            start_ms,
            end_ms,
        })
        .collect()
}

fn weights<'t>(tokens: &'t [&str], start: u64, end: u64) -> impl Iterator<Item = (u64, u64)> + 't {
    let span = u128::from(end.saturating_sub(start));
    let total: u128 = tokens
        .iter()
        .map(|token| token.chars().count().max(1) as u128)
        .sum::<u128>()
        .max(1);
    let mut done: u128 = 0;
    tokens.iter().map(move |token| {
        let from = start + (span * done / total) as u64;
        done += token.chars().count().max(1) as u128;
        let to = start + (span * done / total) as u64;
        (from, to)
    })
}

/// Whitespace tokens, with long tokens split into chunks of `CHUNK_CHARS`
/// characters. A chunk never starts with a combining mark or after a
/// zero-width joiner.
fn tokens(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for token in text.split_whitespace() {
        // Keep long names and URLs intact. The preview wraps them visually.
        if token.len() <= MAX_SUBTITLE_WORD_BYTES && !token.chars().any(is_tight) {
            out.push(token);
            continue;
        }
        let mut begin = 0;
        let mut count = 0;
        let mut joined = false;
        for (index, ch) in token.char_indices() {
            if count >= CHUNK_CHARS && !joined && !is_combining(ch) {
                out.push(&token[begin..index]);
                begin = index;
                count = 0;
            }
            count += 1;
            joined = ch == '\u{200d}';
        }
        out.push(&token[begin..]);
    }
    out
}

fn is_combining(ch: char) -> bool {
    matches!(ch,
        '\u{0300}'..='\u{036f}'
        | '\u{0e31}' | '\u{0e34}'..='\u{0e3a}' | '\u{0e47}'..='\u{0e4e}'
        | '\u{1ab0}'..='\u{1aff}'
        | '\u{1dc0}'..='\u{1dff}'
        | '\u{200c}' | '\u{200d}'
        | '\u{20d0}'..='\u{20ff}'
        | '\u{3099}' | '\u{309a}'
        | '\u{fe00}'..='\u{fe0f}'
        | '\u{fe20}'..='\u{fe2f}'
        | '\u{1f3fb}'..='\u{1f3ff}'
        | '\u{e0020}'..='\u{e007f}'
        | '\u{e0100}'..='\u{e01ef}')
}

/// Scripts written without spaces between words.
fn is_tight(ch: char) -> bool {
    matches!(ch,
        '\u{0e00}'..='\u{0eff}'
        | '\u{1000}'..='\u{109f}'
        | '\u{1780}'..='\u{17ff}'
        | '\u{3000}'..='\u{30ff}'
        | '\u{3400}'..='\u{4dbf}'
        | '\u{4e00}'..='\u{9fff}'
        | '\u{f900}'..='\u{faff}'
        | '\u{ff00}'..='\u{ffef}'
        | '\u{20000}'..='\u{2fa1f}')
}

fn separator(left: &str, right: &str) -> &'static str {
    let (Some(last), Some(first)) = (left.chars().next_back(), right.chars().next()) else {
        return "";
    };
    let closes = matches!(
        first,
        ',' | '.' | '!' | '?' | ';' | ':' | ')' | ']' | '}' | '%' | '\u{2026}'
    );
    let opens = matches!(last, '(' | '[' | '{' | '\u{bf}' | '\u{a1}');
    if (is_tight(last) && is_tight(first)) || closes || opens || last.is_whitespace() {
        ""
    } else {
        " "
    }
}

fn join(words: &[CaptionWord]) -> String {
    let mut text = String::new();
    for word in words {
        let separator = separator(&text, &word.text);
        text.push_str(separator);
        text.push_str(&word.text);
    }
    text
}

/// Byte offset after each word, if all words appear in order in the text.
fn locate(text: &str, words: &[CaptionWord]) -> Option<Vec<usize>> {
    let mut cursor = 0;
    let mut offsets = Vec::with_capacity(words.len());
    for word in words {
        let start = cursor + text[cursor..].find(word.text.as_str())?;
        if let Some(last) = offsets.last_mut() {
            *last += text[cursor..start]
                .bytes()
                .take_while(|b| matches!(b, b',' | b'.'))
                .count();
        }
        cursor = start + word.text.len();
        offsets.push(cursor);
    }
    if let Some(last) = offsets.last_mut() {
        *last += text[cursor..]
            .bytes()
            .take_while(|b| matches!(b, b',' | b'.'))
            .count();
    }
    Some(offsets)
}

const CLOSERS: [char; 9] = [
    '"', '\'', ')', ']', '\u{201d}', '\u{2019}', '\u{300d}', '\u{300f}', '\u{bb}',
];

fn trailing(text: &str) -> Option<char> {
    text.trim_end_matches(CLOSERS).chars().next_back()
}

fn ends_sentence(text: &str) -> bool {
    matches!(
        trailing(text),
        Some(
            '.' | '!'
                | '?'
                | '\u{2026}'
                | '\u{3002}'
                | '\u{ff01}'
                | '\u{ff1f}'
                | '\u{061f}'
                | '\u{0964}'
                | '\u{203c}'
        )
    )
}

fn ends_clause(text: &str) -> bool {
    matches!(
        trailing(text),
        Some(',' | ';' | ':' | '\u{3001}' | '\u{ff0c}' | '\u{ff1b}' | '\u{ff1a}' | '\u{060c}')
    )
}

fn midpoint(start: u64, end: u64) -> u64 {
    start + end.saturating_sub(start) / 2
}

fn clean_text(text: &str) -> Result<String, CoreError> {
    let text = text.replace("\r\n", "\n");
    let text = text.trim();
    if text.is_empty() || text.len() > MAX_SUBTITLE_TEXT_BYTES {
        return Err(CoreError::validation(format!(
            "Subtitle text must have 1 to {MAX_SUBTITLE_TEXT_BYTES} bytes"
        )));
    }
    Ok(text.to_owned())
}

fn check_range(start_ms: u64, end_ms: u64) -> Result<(), CoreError> {
    if start_ms >= end_ms {
        Err(CoreError::validation(
            "Subtitle cue start must be before its end",
        ))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Word;

    fn word(text: &str, start_ms: u64, end_ms: u64) -> Word {
        Word {
            text: text.to_owned(),
            start_ms,
            end_ms,
        }
    }

    fn span(words: Vec<Word>) -> TranscriptSpan {
        let start_ms = words.first().map_or(0, |word| word.start_ms);
        let end_ms = words.last().map_or(0, |word| word.end_ms);
        TranscriptSpan {
            id: "s".to_owned(),
            start_ms,
            end_ms,
            text: words
                .iter()
                .map(|word| word.text.as_str())
                .collect::<Vec<_>>()
                .join(" "),
            words,
        }
    }

    fn untimed(text: &str, start_ms: u64, end_ms: u64) -> TranscriptSpan {
        TranscriptSpan {
            id: "u".to_owned(),
            start_ms,
            end_ms,
            text: text.to_owned(),
            words: Vec::new(),
        }
    }

    fn generate_action(max_words: usize, pause_ms: u64) -> SubtitleAction {
        SubtitleAction::Generate {
            track: 0,
            max_words,
            pause_ms,
            keep_punctuation: true,
        }
    }

    fn texts(track: &SubtitleTrack) -> Vec<&str> {
        track.cues.iter().map(|cue| cue.text.as_str()).collect()
    }

    fn generated(sequence: &Sequence, transcript: &[TranscriptSpan], max: usize) -> SubtitleTrack {
        SubtitleTrack::default()
            .edited(generate_action(max, 700), sequence, transcript)
            .unwrap()
    }

    fn sample() -> Vec<TranscriptSpan> {
        vec![span(vec![
            word("Hello", 1_000, 1_300),
            word("there,", 1_300, 1_600),
            word("my", 1_700, 1_800),
            word("friend.", 1_800, 2_200),
            word("How", 2_300, 2_400),
            word("are", 2_400, 2_500),
            word("you", 2_500, 2_700),
            word("today", 4_000, 4_400),
        ])]
    }

    #[test]
    fn generate_breaks_on_sentences_pauses_and_word_limits() {
        let sequence = Sequence::new(0, 10_000).unwrap();
        let track = generated(&sequence, &sample(), 3);
        assert_eq!(
            texts(&track),
            ["Hello there,", "my friend.", "How are you", "today"]
        );
        let first = &track.cues[0];
        assert_eq!((first.start_ms, first.end_ms), (1_000, 1_600));
        assert_eq!(first.words[1].start_ms, 1_300);
        // A short cue is extended to the minimum time when there is room.
        assert_eq!(track.cues[3].end_ms, 4_500);
        track.validate(sequence.duration_ms()).unwrap();

        let track = generated(&sequence, &sample(), 10);
        assert_eq!(
            texts(&track),
            ["Hello there,", "my friend.", "How are you", "today"]
        );
    }

    #[test]
    fn retained_punctuation_counts_toward_the_cue_limit() {
        let seq = Sequence::new(0, 3000).unwrap();
        let stops = ".".repeat(MAX_SUBTITLE_TEXT_BYTES - 1);
        let source = [span(vec![
            word("intro", 0, 200),
            word("x", 200, 400),
            word(&stops, 400, 500),
        ])];
        let kept = generated(&seq, &source, 7);
        assert_eq!(kept.cues.len(), 2);
        assert_eq!(kept.cues[0].text, "intro");
        assert_eq!(kept.cues[1].text, format!("x{stops}"));
        assert_eq!(kept.cues[1].start_ms, 200);
        let clean = generate(&seq, &source, 0, 7, 700, false).unwrap();
        assert_eq!(clean.len(), 1);
        assert_eq!(clean[0].text, "intro x");
    }

    #[test]
    fn punctuation_keeps_max_length_words_valid() {
        let seq = Sequence::new(0, 3000).unwrap();
        let long = "x".repeat(MAX_SUBTITLE_WORD_BYTES);
        let source = [span(vec![word(&long, 0, 200), word(",", 200, 201)])];
        let track = generated(&seq, &source, 1);
        assert_eq!(track.cues[0].text, format!("{long},"));
        assert_eq!(track.cues[0].words.len(), 1);
        assert_eq!(track.cues[0].words[0].end_ms, 200);
        let mut cue = track.cues[0].clone();
        let mut next = cue.clone();
        next.update("next", 600, 800).unwrap();
        cue.append(next);
        let tail = cue.split(1, "tail".into()).unwrap();
        assert_eq!(cue.text, format!("{long},"));
        assert_eq!(tail.text, "next");
    }

    #[test]
    fn punctuation_keeps_each_standalone_mark() {
        let seq = Sequence::new(0, 3000).unwrap();
        let source = [span(vec![
            word("Wait", 0, 200),
            word(".", 200, 201),
            word(".", 201, 202),
            word(".", 202, 203),
            word("what?", 300, 500),
        ])];
        assert_eq!(texts(&generated(&seq, &source, 1)), ["Wait...", "what?"]);
    }

    #[test]
    fn punctuation_in_passage_does_not_duplicate_timed_words() {
        let seq = Sequence::new(0, 3000).unwrap();
        let raw = span(vec![word("hello", 0, 200)]);
        let mut punctuated = raw.clone();
        punctuated.text.push(',');
        for spans in [[punctuated.clone(), raw.clone()], [raw, punctuated]] {
            assert_eq!(texts(&generated(&seq, &spans, 1)), ["hello,"]);
            let clean = generate(&seq, &spans, 0, 1, 0, false).unwrap();
            assert_eq!(clean[0].text, "hello");
        }
    }

    #[test]
    fn punctuation_breaks_before_cleanup_and_never_changes_model_times() {
        let seq = Sequence::new(0, 5000).unwrap();
        let mut passage = span(vec![
            word("Chat", 0, 300),
            word("we", 310, 450),
            word("won", 460, 650),
        ]);
        passage.text = "Chat, we won.".into();
        let spans = vec![
            passage,
            span(vec![
                word("1,000.50", 700, 800),
                word(",", 800, 810),
                word("really?", 820, 950),
                word("\"Yes.\"", 950, 1000),
            ]),
        ];
        let clean = generate(&seq, &spans, 0, 10, 0, false).unwrap();
        let kept = generate(&seq, &spans, 0, 10, 0, true).unwrap();
        let lines = |cues: &[SubtitleCue]| cues.iter().map(|c| c.text.clone()).collect::<Vec<_>>();
        assert_eq!(
            lines(&clean),
            ["Chat", "we won", "1,000.50", "really?", "\"Yes\""]
        );
        assert_eq!(
            lines(&kept),
            ["Chat,", "we won.", "1,000.50,", "really?", "\"Yes.\""]
        );
        for (a, b) in clean.iter().zip(&kept) {
            assert_eq!((a.start_ms, a.end_ms), (b.start_ms, b.end_ms));
            assert_eq!(a.words.len(), b.words.len());
        }
        assert_eq!(clean[2].words[0].end_ms, 800);
        assert_eq!(clean[1].words[1].text, "won");
    }

    #[test]
    fn moving_a_boundary_keeps_both_ids_all_words_and_outer_bounds() {
        let seq = Sequence::new(0, 5000).unwrap();
        let initial = generated(&seq, &sample(), 10);
        let action = |n| SubtitleAction::MoveBoundary {
            id: initial.cues[0].id.clone(),
            next_id: initial.cues[1].id.clone(),
            after_word: n,
        };
        let mut track = initial.clone();
        for (n, at, expected) in [
            (1, 1300, ["Hello", "there, my friend."]),
            (3, 1800, ["Hello there, my", "friend."]),
        ] {
            track = track.edited(action(n), &seq, &[]).unwrap();
            assert_eq!(&texts(&track)[..2], &expected);
            let [a, b] = &track.cues[..2] else {
                unreachable!()
            };
            assert_eq!(a.id, initial.cues[0].id);
            assert_eq!(b.id, initial.cues[1].id);
            assert_eq!(
                (a.start_ms, a.end_ms, b.start_ms, b.end_ms),
                (1000, at, at, 2200)
            );
            assert!(
                track
                    .cues
                    .iter()
                    .flat_map(|c| &c.words)
                    .eq(initial.cues.iter().flat_map(|c| &c.words))
            );
        }
        for n in [0, 4, usize::MAX] {
            assert!(track.edited(action(n), &seq, &[]).is_err());
        }
        track.cues[0].words[0].end_ms = 1650;
        assert!(track.edited(action(1), &seq, &[]).is_err());
        track.cues.swap(1, 2);
        assert_eq!(
            track.edited(action(1), &seq, &[]).unwrap_err().code,
            ErrorCode::Conflict
        );
    }

    #[test]
    fn continuous_split_preserves_caption_word_times() {
        let mut sequence = Sequence::new(0, 5000).unwrap();
        let before = generated(&sequence, &sample(), 7);
        sequence
            .apply(
                crate::EditAction::Split {
                    id: sequence.segments[0].id.clone(),
                    at_ms: 1100,
                },
                5000,
            )
            .unwrap();
        let after = generated(&sequence, &sample(), 7);
        assert_eq!(texts(&before), texts(&after));
        assert_eq!(before.cues[0].words, after.cues[0].words);
    }

    #[test]
    fn generate_maps_cut_segments_and_repeats() {
        let mut sequence = Sequence::new(1_000, 1_760).unwrap();
        // Second segment repeats the first range, then a jump to 4_000.
        let mut repeat = sequence.segments[0].clone();
        repeat.id = "repeat".to_owned();
        repeat.at_ms = 760;
        let mut jump = sequence.segments[0].clone();
        jump.id = "jump".to_owned();
        jump.at_ms = 1_520;
        jump.start_ms = 4_000;
        jump.end_ms = 4_500;
        sequence.segments.push(repeat);
        sequence.segments.push(jump);
        sequence.validate(10_000).unwrap();

        let transcript = sample();
        let track = generated(&sequence, &transcript, 10);
        assert_eq!(
            texts(&track),
            ["Hello there,", "my", "Hello there,", "my", "today"]
        );
        assert_eq!(track.cues[0].start_ms, 0);
        assert_eq!(track.cues[2].start_ms, 760);
        // The word at source 1_700..1_800 is clipped at the cut.
        assert_eq!(track.cues[1].words[0].end_ms, 760);
        assert_eq!(track.cues[1].end_ms, 760);
        assert_eq!(
            (track.cues[4].start_ms, track.cues[4].words[0].end_ms),
            (1_520, 1_920)
        );
        // The transcript is not changed.
        assert_eq!(transcript, sample());
    }

    #[test]
    fn generate_breaks_at_a_cut_even_without_a_pause() {
        let mut sequence = Sequence::new(1_000, 1_600).unwrap();
        let mut next = sequence.segments[0].clone();
        next.id = "b".to_owned();
        next.at_ms = 600;
        next.start_ms = 2_300;
        next.end_ms = 2_700;
        sequence.segments.push(next);
        let track = SubtitleTrack::default()
            .edited(generate_action(10, 0), &sequence, &sample())
            .unwrap();
        assert_eq!(texts(&track), ["Hello there,", "How are you"]);
        assert_eq!(track.cues[0].end_ms, 600);
    }

    #[test]
    fn generate_uses_only_the_chosen_track() {
        let mut sequence = Sequence::new(1_000, 2_000).unwrap();
        let mut upper = sequence.segments[0].clone();
        upper.id = "upper".to_owned();
        upper.track = 1;
        upper.start_ms = 4_000;
        upper.end_ms = 4_500;
        sequence.segments.push(upper);
        let track = SubtitleTrack::default()
            .edited(
                SubtitleAction::Generate {
                    track: 1,
                    max_words: 5,
                    pause_ms: 0,
                    keep_punctuation: true,
                },
                &sequence,
                &sample(),
            )
            .unwrap();
        assert_eq!(texts(&track), ["today"]);
    }

    #[test]
    fn overlapping_chunks_keep_repetitions_with_identical_timestamps() {
        let no = word("no", 1000, 1000);
        let spans = [
            span(vec![no.clone(), no.clone()]),
            span(vec![no.clone()]),
            span(vec![no.clone(), no]),
        ];
        let track = generated(&Sequence::new(0, 2000).unwrap(), &spans, 7);
        assert_eq!(texts(&track), ["no no"]);
        assert_eq!(track.cues[0].words.len(), 2);
    }

    #[test]
    fn same_start_preserves_transcript_order_after_midpoint_lookup() {
        let spans = [span(vec![
            word("first", 1000, 1500),
            word("second", 1000, 1200),
        ])];
        let track = generated(&Sequence::new(0, 2000).unwrap(), &spans, 7);
        assert_eq!(texts(&track), ["first second"]);
        assert_eq!(track.cues[0].words[0].end_ms, 1500);
    }

    #[test]
    fn mixed_timing_merge_can_split_on_either_side() {
        let sequence = Sequence::new(0, 3000).unwrap();
        let original = generated(
            &sequence,
            &[span(vec![word("one", 100, 450), word("two", 1800, 2150)])],
            1,
        );
        for untimed in 0..2 {
            let mut track = original.clone();
            track.cues[untimed].words.clear();
            let id = track.cues[0].id.clone();
            let merged = track
                .edited(
                    SubtitleAction::Merge {
                        id: id.clone(),
                        next: true,
                    },
                    &sequence,
                    &[],
                )
                .unwrap();
            let words = &merged.cues[0].words;
            assert_eq!(words.len(), 2);
            assert_eq!(words[1 - untimed], original.cues[1 - untimed].words[0]);
            assert_eq!(words[untimed].end_ms, original.cues[untimed].end_ms);
            let split = merged
                .edited(SubtitleAction::Split { id, after_word: 1 }, &sequence, &[])
                .unwrap();
            assert_eq!(texts(&split), ["one", "two"]);
            assert_eq!(split.cues[1].start_ms, 1800);
        }
    }

    #[test]
    fn generate_spreads_untimed_spans_and_skips_duplicates() {
        let sequence = Sequence::new(0, 20_000).unwrap();
        let transcript = vec![
            untimed("one two three four", 1_000, 2_000),
            span(vec![word("five", 3_000, 3_200), word("six", 3_200, 3_400)]),
            // An overlapping chunk repeats a word with identical timing.
            span(vec![word("six", 3_200, 3_400), word("seven", 3_400, 3_600)]),
            untimed("   ", 5_000, 6_000),
        ];
        let track = generated(&sequence, &transcript, 3);
        assert_eq!(texts(&track), ["one two three", "four", "five six seven"]);
        let words = &track.cues[0].words;
        assert_eq!((words[0].start_ms, words[0].end_ms), (1_000, 1_200));
        assert_eq!(words[2].end_ms, 1_733);
    }

    #[test]
    fn extracting_unaligned_words_keeps_the_valid_display_text() {
        let mut seq = Sequence::new(0, 600).unwrap();
        seq.subtitles.cues.push(SubtitleCue {
            id: "corrected".into(),
            text: "x".into(),
            start_ms: 0,
            end_ms: 600,
            words: (0..6)
                .map(|i| CaptionWord {
                    text: "a".repeat(200),
                    start_ms: i * 100,
                    end_ms: (i + 1) * 100,
                })
                .collect(),
        });
        seq.validate(600).unwrap();
        let clip = seq.extract(100, 600).unwrap();
        let cue = &clip.subtitles.cues[0];
        assert_eq!(cue.text, "x");
        assert_eq!(cue.words.len(), 5);
        assert_eq!((cue.words[0].start_ms, cue.words[4].end_ms), (0, 500));
        clip.validate(600).unwrap();
    }

    #[test]
    fn clipped_text_preserves_unbroken_tokens_and_original_spacing() {
        let seq = Sequence::new(0, 1000).unwrap();
        let add = |text: String| {
            SubtitleTrack::default()
                .edited(
                    SubtitleAction::Add {
                        start_ms: 0,
                        end_ms: 1000,
                        text,
                    },
                    &seq,
                    &[],
                )
                .unwrap()
        };
        let clipped = add("a".repeat(1000)).window(0, 984);
        clipped.validate(984).unwrap();
        assert_eq!(clipped.cues[0].text, "a".repeat(984));
        assert_eq!(
            add("a  b\nc  d".into()).window(250, 750).cues[0].text,
            "b\nc"
        );
    }

    #[test]
    fn overlapping_words_move_together_or_reject_an_impossible_limit() {
        let seq = Sequence::new(0, 2000).unwrap();
        let track = generated(&seq, &sample(), 7);
        let original = track.clone();
        for pair in [
            [word("a", 100, 500), word("b", 300, 400)],
            [word("a", 100, 100), word("b", 100, 100)],
        ] {
            let spans = [span(vec![
                word("intro", 0, 90),
                pair[0].clone(),
                pair[1].clone(),
            ])];
            let error = track
                .edited(generate_action(1, 0), &seq, &spans)
                .unwrap_err();
            assert!(error.message.contains("word limit"));
            assert_eq!(track, original);
            let ok = generated(&seq, &spans, 2);
            assert_eq!(texts(&ok), ["intro", "a b"]);
            assert_eq!(ok.cues[1].words[0].end_ms, pair[0].end_ms);
        }
    }

    #[test]
    fn generate_handles_zero_width_and_overlapping_words() {
        let sequence = Sequence::new(0, 5_000).unwrap();
        let transcript = vec![span(vec![
            word("a", 1_000, 1_000),
            word("b", 1_000, 1_000),
            word("c", 900, 1_400),
            word("d.", 1_200, 1_100),
            word("e", 1_150, 1_150),
            word("f", 4_999, 4_999),
        ])];
        let track = generated(&sequence, &transcript, 6);
        track.validate(5_000).unwrap();
        // Cue starts strictly increase.
        for pair in track.cues.windows(2) {
            assert!(pair[0].start_ms < pair[1].start_ms);
            assert!(pair[0].end_ms <= pair[1].start_ms);
        }
        assert_eq!(track.cues.last().unwrap().end_ms, 5_000);
        let all: usize = track.cues.iter().map(|cue| cue.words.len()).sum();
        assert_eq!(all, 6);
    }

    #[test]
    fn generate_handles_multilingual_text() {
        let sequence = Sequence::new(0, 20_000).unwrap();
        let transcript = vec![
            span(vec![
                word("\u{4eca}\u{65e5}", 1_000, 1_200),
                word("\u{306f}", 1_200, 1_300),
                word("\u{6674}\u{308c}\u{3002}", 1_300, 1_600),
                word("\u{c7}a", 2_000, 2_200),
                word("va?", 2_200, 2_400),
            ]),
            untimed(
                "\u{8fd9}\u{662f}\u{4e00}\u{4e2a}\u{6ca1}\u{6709}\u{7a7a}\u{683c}\u{7684}\u{5f88}\u{957f}\u{5f88}\u{957f}\u{5f88}\u{957f}\u{5f88}\u{957f}\u{5f88}\u{957f}\u{5f88}\u{957f}\u{7684}\u{53e5}\u{5b50}\u{800c}\u{4e14}\u{8fd8}\u{5728}\u{7ee7}\u{7eed}",
                3_000,
                6_000,
            ),
            span(vec![
                word("\u{645}\u{631}\u{62d}\u{628}\u{627}", 7_000, 7_300),
                word("\u{628}\u{643}\u{61f}", 7_300, 7_600),
            ]),
        ];
        let track = generated(&sequence, &transcript, 8);
        let names = texts(&track);
        assert_eq!(names[0], "\u{4eca}\u{65e5}\u{306f}\u{6674}\u{308c}\u{3002}");
        assert_eq!(names[1], "\u{c7}a va?");
        assert_eq!(
            names[2..names.len() - 1].concat(),
            "\u{8fd9}\u{662f}\u{4e00}\u{4e2a}\u{6ca1}\u{6709}\u{7a7a}\u{683c}\u{7684}\u{5f88}\u{957f}\u{5f88}\u{957f}\u{5f88}\u{957f}\u{5f88}\u{957f}\u{5f88}\u{957f}\u{5f88}\u{957f}\u{7684}\u{53e5}\u{5b50}\u{800c}\u{4e14}\u{8fd8}\u{5728}\u{7ee7}\u{7eed}"
        );
        assert_eq!(
            names[names.len() - 1],
            "\u{645}\u{631}\u{62d}\u{628}\u{627} \u{628}\u{643}\u{61f}"
        );
        track.validate(20_000).unwrap();
    }

    #[test]
    fn chunks_do_not_split_combining_marks() {
        let text = format!("{}e\u{301}x", "\u{4eca}".repeat(CHUNK_CHARS - 1));
        let parts = tokens(&text);
        assert_eq!(parts.concat(), text);
        assert!(parts[1].starts_with('x'));
        let url = "https://example.com/clip-with-a-long-name";
        assert_eq!(tokens(url), [url]);
    }

    #[test]
    fn generate_errors_without_speech_and_keeps_cues() {
        let sequence = Sequence::new(0, 10_000).unwrap();
        let track = generated(&sequence, &sample(), 3);
        let far = vec![span(vec![word("late", 50_000, 50_500)])];
        let error = track
            .edited(generate_action(3, 700), &sequence, &far)
            .unwrap_err();
        assert!(error.message.contains("No transcript speech"));
        let error = track
            .edited(generate_action(0, 700), &sequence, &sample())
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Validation);
        let error = track
            .edited(
                SubtitleAction::Generate {
                    track: TRACKS,
                    max_words: 3,
                    pause_ms: 0,
                    keep_punctuation: true,
                },
                &sequence,
                &sample(),
            )
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Validation);
        assert_eq!(track.cues.len(), 4);
    }

    #[test]
    fn generate_preserves_style_and_replaces_cues() {
        let sequence = Sequence::new(0, 10_000).unwrap();
        let mut track = generated(&sequence, &sample(), 3);
        track.style = SubtitleStyle::default();
        let again = track
            .edited(generate_action(10, 700), &sequence, &sample())
            .unwrap();
        assert_eq!(again.style, track.style);
        assert_eq!(again.cues.len(), 4);
    }

    #[test]
    fn merge_and_split_preserve_text() {
        let sequence = Sequence::new(0, 10_000).unwrap();
        let transcript = sample();
        let track = generated(&sequence, &transcript, 3);
        let first = track.cues[0].id.clone();
        let second = track.cues[1].id.clone();
        let merged = track
            .edited(
                SubtitleAction::Merge {
                    id: second.clone(),
                    next: false,
                },
                &sequence,
                &transcript,
            )
            .unwrap();
        assert_eq!(merged.cues[0].text, "Hello there, my friend.");
        assert_eq!(merged.cues[0].id, second);
        assert_eq!(merged.cues[0].words.len(), 4);
        assert_eq!(
            (merged.cues[0].start_ms, merged.cues[0].end_ms),
            (1_000, 2_200)
        );

        let split = merged
            .edited(
                SubtitleAction::Split {
                    id: second.clone(),
                    after_word: 2,
                },
                &sequence,
                &transcript,
            )
            .unwrap();
        assert_eq!(split.cues[0].text, "Hello there,");
        assert_eq!(split.cues[1].text, "my friend.");
        assert_eq!(split.cues[0].end_ms, 1_700);
        assert_eq!(split.cues[1].start_ms, 1_700);
        assert_eq!(split.cues[1].words[0].start_ms, 1_700);
        assert_ne!(split.cues[1].id, first);

        for after_word in [0, 4] {
            assert!(
                merged
                    .edited(
                        SubtitleAction::Split {
                            id: second.clone(),
                            after_word,
                        },
                        &sequence,
                        &transcript,
                    )
                    .is_err()
            );
        }
        let last = track.cues[3].id.clone();
        let error = track
            .edited(
                SubtitleAction::Merge {
                    id: last,
                    next: true,
                },
                &sequence,
                &transcript,
            )
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Validation);
    }

    #[test]
    fn split_keeps_line_breaks_and_tight_text() {
        let sequence = Sequence::new(0, 10_000).unwrap();
        let track = SubtitleTrack::default()
            .edited(
                SubtitleAction::Add {
                    start_ms: 0,
                    end_ms: 1_000,
                    text: "first line\nsecond".to_owned(),
                },
                &sequence,
                &[],
            )
            .unwrap();
        let id = track.cues[0].id.clone();
        let split = track
            .edited(SubtitleAction::Split { id, after_word: 2 }, &sequence, &[])
            .unwrap();
        assert_eq!(texts(&split), ["first line", "second"]);

        let transcript = vec![span(vec![
            word("\u{4eca}\u{65e5}", 1_000, 1_200),
            word("\u{306f}", 1_200, 1_300),
            word("\u{6674}\u{308c}", 1_300, 1_600),
        ])];
        let track = generated(&sequence, &transcript, 5);
        let id = track.cues[0].id.clone();
        let split = track
            .edited(
                SubtitleAction::Split { id, after_word: 1 },
                &sequence,
                &transcript,
            )
            .unwrap();
        assert_eq!(
            texts(&split),
            ["\u{4eca}\u{65e5}", "\u{306f}\u{6674}\u{308c}"]
        );
    }

    #[test]
    fn update_keeps_or_retimes_words() {
        let sequence = Sequence::new(0, 10_000).unwrap();
        let transcript = sample();
        let track = generated(&sequence, &transcript, 3);
        let id = track.cues[2].id.clone();
        let update = |track: &SubtitleTrack, text: &str, start_ms, end_ms| {
            track.edited(
                SubtitleAction::Update {
                    id: id.clone(),
                    text: text.to_owned(),
                    start_ms,
                    end_ms,
                },
                &sequence,
                &transcript,
            )
        };

        // A spelling fix with the same word count keeps model timings.
        let fixed = update(&track, "How are ya", 2_300, 2_800).unwrap();
        assert_eq!(fixed.cues[2].words[2].text, "ya");
        assert_eq!(fixed.cues[2].words[2].start_ms, 2_500);

        // A same-length move shifts the words.
        let moved = update(&track, "How are you", 2_400, 2_900).unwrap();
        assert_eq!(moved.cues[2].words[0].start_ms, 2_400);

        // A new word count retimes evenly, so a split still works.
        let rewritten = update(&track, "How are you doing now", 2_300, 3_300).unwrap();
        let cue = &rewritten.cues[2];
        assert_eq!(cue.words.len(), 5);
        assert_eq!(cue.words[0].start_ms, 2_300);
        assert_eq!(cue.words[4].end_ms, 3_300);
        let split = rewritten
            .edited(
                SubtitleAction::Split {
                    id: id.clone(),
                    after_word: 3,
                },
                &sequence,
                &transcript,
            )
            .unwrap();
        assert_eq!(split.cues[2].text, "How are you");
        assert_eq!(split.cues[3].text, "doing now");

        // Overlap with a neighbor, an empty text and a bad range fail.
        assert_eq!(
            update(&track, "x", 2_000, 2_800).unwrap_err().code,
            ErrorCode::Conflict
        );
        assert!(update(&track, "  ", 2_300, 2_800).is_err());
        assert!(update(&track, "x", 2_800, 2_800).is_err());
        assert!(update(&track, "x", 9_000, 10_001).is_err());

        // Moving a cue into a later gap keeps the cues sorted.
        let later = update(&track, "How are you", 6_000, 6_500).unwrap();
        assert_eq!(later.cues[3].id, id);
        later.validate(10_000).unwrap();
    }

    #[test]
    fn add_delete_and_active_lookup() {
        let sequence = Sequence::new(0, 10_000).unwrap();
        let mut track = SubtitleTrack::default();
        assert!(track.is_default());
        for (start_ms, end_ms, text) in [(5_000, 6_000, "b"), (1_000, 2_000, "a")] {
            track = track
                .edited(
                    SubtitleAction::Add {
                        start_ms,
                        end_ms,
                        text: text.to_owned(),
                    },
                    &sequence,
                    &[],
                )
                .unwrap();
        }
        assert!(!track.is_default());
        assert_eq!(texts(&track), ["a", "b"]);
        assert_eq!(track.active(999), None);
        assert_eq!(track.active(1_000).unwrap().text, "a");
        assert_eq!(track.active(1_999).unwrap().text, "a");
        assert_eq!(track.active(2_000), None);
        assert_eq!(track.active(5_500).unwrap().text, "b");
        assert_eq!(track.active(6_000), None);

        let overlap = track.edited(
            SubtitleAction::Add {
                start_ms: 1_500,
                end_ms: 2_500,
                text: "c".to_owned(),
            },
            &sequence,
            &[],
        );
        assert_eq!(overlap.unwrap_err().code, ErrorCode::Conflict);
        let outside = track.edited(
            SubtitleAction::Add {
                start_ms: 9_500,
                end_ms: 10_500,
                text: "c".to_owned(),
            },
            &sequence,
            &[],
        );
        assert!(outside.is_err());

        let id = track.cues[0].id.clone();
        let deleted = track
            .edited(SubtitleAction::Delete { id: id.clone() }, &sequence, &[])
            .unwrap();
        assert_eq!(texts(&deleted), ["b"]);
        let missing = deleted
            .edited(SubtitleAction::Delete { id }, &sequence, &[])
            .unwrap_err();
        assert_eq!(missing.code, ErrorCode::NotFound);

        let styled = deleted
            .edited(
                SubtitleAction::SetStyle {
                    style: SubtitleStyle::default(),
                },
                &sequence,
                &[],
            )
            .unwrap();
        assert_eq!(styled.style, SubtitleStyle::default());
    }

    #[test]
    fn validate_rejects_bad_cues() {
        let cue = |id: &str, start_ms, end_ms| SubtitleCue {
            id: id.to_owned(),
            start_ms,
            end_ms,
            text: "hi".to_owned(),
            words: vec![CaptionWord {
                text: "hi".to_owned(),
                start_ms,
                end_ms,
            }],
        };
        let ok = SubtitleTrack {
            cues: vec![cue("a", 0, 100), cue("b", 100, 200)],
            style: SubtitleStyle::default(),
        };
        ok.validate(200).unwrap();
        assert!(ok.validate(199).is_err());

        let mut bad = ok.clone();
        bad.cues.swap(0, 1);
        assert!(bad.validate(200).is_err());
        let mut bad = ok.clone();
        bad.cues[1].id = "a".to_owned();
        assert!(bad.validate(200).is_err());
        let mut bad = ok.clone();
        bad.cues[0].id = "bad id".to_owned();
        assert!(bad.validate(200).is_err());
        let mut bad = ok.clone();
        bad.cues[0].words[0].end_ms = 150;
        assert!(bad.validate(200).is_err());
        let mut bad = ok.clone();
        bad.cues[0].text = "a\u{7}".to_owned();
        assert!(bad.validate(200).is_err());
        let mut bad = ok.clone();
        bad.cues[0].text = "x".repeat(MAX_SUBTITLE_TEXT_BYTES + 1);
        assert!(bad.validate(200).is_err());
        let mut bad = ok.clone();
        bad.cues[0].start_ms = 100;
        assert!(bad.validate(200).is_err());
    }

    #[test]
    fn serde_uses_op_tags_and_rejects_unknown_fields() {
        let action: SubtitleAction =
            serde_json::from_str(r#"{"op":"split","id":"a","after_word":2}"#).unwrap();
        assert_eq!(
            action,
            SubtitleAction::Split {
                id: "a".to_owned(),
                after_word: 2
            }
        );
        assert!(
            serde_json::from_str::<SubtitleAction>(r#"{"op":"delete","id":"a","x":1}"#).is_err()
        );
        let track: SubtitleTrack = serde_json::from_str("{}").unwrap();
        assert!(track.is_default());
        assert!(serde_json::from_str::<SubtitleTrack>(r#"{"cues":[],"other":1}"#).is_err());
        let sequence = Sequence::new(0, 10_000).unwrap();
        let generated = generated(&sequence, &sample(), 3);
        let json = serde_json::to_string(&generated).unwrap();
        assert_eq!(
            serde_json::from_str::<SubtitleTrack>(&json).unwrap(),
            generated
        );
    }

    #[test]
    fn generate_scales_to_long_transcripts() {
        // About ten hours of speech: 180_000 words in 3_000 spans.
        let transcript: Vec<TranscriptSpan> = (0..3_000_u64)
            .map(|index| {
                let base = index * 12_000;
                span(
                    (0..60_u64)
                        .map(|n| {
                            let text = if n % 10 == 9 { "end." } else { "word" };
                            word(text, base + n * 200, base + n * 200 + 150)
                        })
                        .collect(),
                )
            })
            .collect();
        let mut sequence = Sequence::new(0, 18_000_000).unwrap();
        let mut second = sequence.segments[0].clone();
        second.id = "second".to_owned();
        second.at_ms = 18_000_000;
        second.start_ms = 18_000_000;
        second.end_ms = 36_000_000;
        sequence.segments.push(second);
        let started = std::time::Instant::now();
        let track = SubtitleTrack::default()
            .edited(generate_action(10, 500), &sequence, &transcript)
            .unwrap();
        assert_eq!(track.cues.len(), 18_000);
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }
}
