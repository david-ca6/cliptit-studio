//! Multitrack edit sequence for one source VOD.
//!
//! A sequence has `TRACKS` stacked, linked audio/video lanes. Lane 0 is the
//! base lane and lane `TRACKS - 1` is the top lane. Every segment references a
//! range of the same source VOD. At any timeline position the topmost segment
//! supplies the picture, and the audio of all active segments is mixed.
//!
//! All times are integer milliseconds. `at_ms` is the position on the edit
//! timeline. `start_ms` and `end_ms` are positions on the source timeline.
//! Keyframe offsets are local to the segment, from 0 to the segment duration.

use crate::error::{CoreError, ErrorCode};
use crate::model::random_id;
use serde::{Deserialize, Serialize};

/// Number of stacked lanes. Lane 0 is the base lane.
pub const TRACKS: usize = 3;
/// Maximum number of segments in one sequence.
pub const MAX_SEGMENTS: usize = 10_000;
/// Maximum number of keyframes in one parameter envelope.
pub const MAX_KEYFRAMES: usize = 1_000;
/// Maximum timeline or source position (1000 hours).
pub const MAX_TIMELINE_MS: u64 = 3_600_000_000;
/// Maximum segment ID length in bytes.
pub const MAX_SEGMENT_ID_LEN: usize = 64;
/// Minimum and maximum zoom factor.
pub const MIN_ZOOM: f32 = 1.0;
pub const MAX_ZOOM: f32 = 4.0;
/// Minimum and maximum linear gain for segment volume and track levels.
pub const MIN_VOLUME: f32 = 0.0;
pub const MAX_VOLUME: f32 = 1.0;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Parameter {
    Zoom,
    CenterX,
    CenterY,
    Volume,
}

impl Parameter {
    pub const ALL: [Self; 4] = [Self::Zoom, Self::CenterX, Self::CenterY, Self::Volume];
    fn range(self) -> (f32, f32) {
        match self {
            Self::CenterX | Self::CenterY => (0., 1.),
            Self::Zoom => (MIN_ZOOM, MAX_ZOOM),
            Self::Volume => (MIN_VOLUME, MAX_VOLUME),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Zoom => "zoom",
            Self::CenterX => "center_x",
            Self::CenterY => "center_y",
            Self::Volume => "volume",
        }
    }

    fn check(self, value: f32) -> Result<(), CoreError> {
        let (min, max) = self.range();
        if value.is_finite() && (min..=max).contains(&value) {
            Ok(())
        } else {
            Err(CoreError::validation(format!(
                "{} must be a finite value from {min} to {max}",
                self.name()
            )))
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Keyframe {
    /// Offset from the segment start on the edit timeline.
    pub offset_ms: u64,
    pub value: f32,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Segment {
    pub id: String,
    pub track: usize,
    /// Position on the edit timeline.
    pub at_ms: u64,
    /// Source range start (inclusive).
    pub start_ms: u64,
    /// Source range end (exclusive).
    pub end_ms: u64,
    /// Crop zoom, 1 to 4. Used when `zoom_keys` is empty.
    pub zoom: f32,
    /// Horizontal crop position from the left edge (0) to the right edge (1).
    #[serde(default = "midpoint")]
    pub center_x: f32,
    /// Vertical crop position from the top edge (0) to the bottom edge (1).
    #[serde(default = "midpoint")]
    pub center_y: f32,
    #[serde(default)]
    pub center_x_keys: Vec<Keyframe>,
    #[serde(default)]
    pub center_y_keys: Vec<Keyframe>,
    /// Linear gain, 0 to 1. Used when `volume_keys` is empty.
    pub volume: f32,
    #[serde(default)]
    pub zoom_keys: Vec<Keyframe>,
    #[serde(default)]
    pub volume_keys: Vec<Keyframe>,
}

fn midpoint() -> f32 {
    0.5
}
impl Segment {
    fn create(track: usize, at_ms: u64, start_ms: u64, end_ms: u64) -> Result<Self, CoreError> {
        Ok(Self {
            id: random_id()?,
            track,
            at_ms,
            start_ms,
            end_ms,
            zoom: 1.0,
            center_x: 0.5,
            center_y: 0.5,
            center_x_keys: vec![],
            center_y_keys: vec![],
            volume: 1.0,
            zoom_keys: Vec::new(),
            volume_keys: Vec::new(),
        })
    }

    pub fn duration_ms(&self) -> u64 {
        self.end_ms.saturating_sub(self.start_ms)
    }

    /// Edit timeline end. Saturates; validation rejects overflow.
    pub fn timeline_end_ms(&self) -> u64 {
        self.at_ms.saturating_add(self.duration_ms())
    }

    /// Parameter value at a local offset. Interpolates linearly between keys
    /// and holds the first and last key values outside the key range.
    pub fn value(&self, parameter: Parameter, offset_ms: u64) -> f32 {
        let keys = self.keys(parameter);
        let Some(first) = keys.first() else {
            return self.base(parameter);
        };
        if offset_ms <= first.offset_ms {
            return first.value;
        }
        let last = &keys[keys.len() - 1];
        if offset_ms >= last.offset_ms {
            return last.value;
        }
        // keys are strictly increasing, so a right neighbor exists.
        let index = keys.partition_point(|key| key.offset_ms <= offset_ms);
        let left = &keys[index - 1];
        let right = &keys[index];
        if left.offset_ms == offset_ms {
            return left.value;
        }
        let span = (right.offset_ms - left.offset_ms) as f64;
        let t = (offset_ms - left.offset_ms) as f64 / span;
        let value = left.value as f64 + (right.value as f64 - left.value as f64) * t;
        value as f32
    }

    fn base(&self, parameter: Parameter) -> f32 {
        match parameter {
            Parameter::Zoom => self.zoom,
            Parameter::CenterX => self.center_x,
            Parameter::CenterY => self.center_y,
            Parameter::Volume => self.volume,
        }
    }

    fn base_mut(&mut self, parameter: Parameter) -> &mut f32 {
        match parameter {
            Parameter::Zoom => &mut self.zoom,
            Parameter::CenterX => &mut self.center_x,
            Parameter::CenterY => &mut self.center_y,
            Parameter::Volume => &mut self.volume,
        }
    }

    pub fn keys(&self, parameter: Parameter) -> &[Keyframe] {
        match parameter {
            Parameter::Zoom => &self.zoom_keys,
            Parameter::CenterX => &self.center_x_keys,
            Parameter::CenterY => &self.center_y_keys,
            Parameter::Volume => &self.volume_keys,
        }
    }

    fn keys_mut(&mut self, parameter: Parameter) -> &mut Vec<Keyframe> {
        match parameter {
            Parameter::Zoom => &mut self.zoom_keys,
            Parameter::CenterX => &mut self.center_x_keys,
            Parameter::CenterY => &mut self.center_y_keys,
            Parameter::Volume => &mut self.volume_keys,
        }
    }

    fn validate(&self, duration_ms: u64) -> Result<(), CoreError> {
        validate_id(&self.id)?;
        if self.track >= TRACKS {
            return Err(CoreError::validation(format!(
                "Segment track must be below {TRACKS}"
            )));
        }
        check_range(self.start_ms, self.end_ms, duration_ms)?;
        let end = self
            .at_ms
            .checked_add(self.duration_ms())
            .filter(|end| *end <= MAX_TIMELINE_MS);
        if end.is_none() {
            return Err(CoreError::validation(
                "Segment timeline end exceeds the maximum timeline length",
            ));
        }
        for parameter in Parameter::ALL {
            parameter.check(self.base(parameter))?;
            let keys = self.keys(parameter);
            if keys.len() > MAX_KEYFRAMES {
                return Err(CoreError::validation(format!(
                    "A {} envelope can have at most {MAX_KEYFRAMES} keyframes",
                    parameter.name()
                )));
            }
            let mut previous: Option<u64> = None;
            for key in keys {
                if key.offset_ms > self.duration_ms() {
                    return Err(CoreError::validation(
                        "Keyframe offset must be inside the segment",
                    ));
                }
                if previous.is_some_and(|offset| key.offset_ms <= offset) {
                    return Err(CoreError::validation(
                        "Keyframe offsets must be strictly increasing",
                    ));
                }
                previous = Some(key.offset_ms);
                parameter.check(key.value)?;
            }
        }
        Ok(())
    }

    /// Split at a local offset strictly inside the segment. The left part
    /// keeps this segment's ID. Envelopes get an exact key at the cut so the
    /// value is continuous across it.
    fn split(&mut self, local_ms: u64) -> Result<Segment, CoreError> {
        let mut right = self.clone();
        right.id = random_id()?;
        right.at_ms = self.at_ms + local_ms;
        right.start_ms = self.start_ms + local_ms;
        self.end_ms = right.start_ms;
        for parameter in Parameter::ALL {
            if self.keys(parameter).is_empty() {
                continue;
            }
            let cut = self.value(parameter, local_ms);
            let keys = std::mem::take(self.keys_mut(parameter));
            let mut left_keys: Vec<Keyframe> = keys
                .iter()
                .filter(|key| key.offset_ms < local_ms)
                .cloned()
                .collect();
            // Outside the envelope the nearest key already holds the value.
            if keys.last().unwrap().offset_ms >= local_ms {
                left_keys.push(Keyframe {
                    offset_ms: local_ms,
                    value: cut,
                });
            }
            let mut right_keys = Vec::new();
            if keys[0].offset_ms <= local_ms {
                right_keys.push(Keyframe {
                    offset_ms: 0,
                    value: cut,
                });
            }
            right_keys.extend(
                keys.iter()
                    .filter(|key| key.offset_ms > local_ms)
                    .map(|key| Keyframe {
                        offset_ms: key.offset_ms - local_ms,
                        value: key.value,
                    }),
            );
            *self.keys_mut(parameter) = left_keys;
            *right.keys_mut(parameter) = right_keys;
        }
        Ok(right)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum EditAction {
    SetVertical {
        vertical: bool,
    },
    Split {
        id: String,
        at_ms: u64,
    },
    Delete {
        id: String,
        ripple: bool,
    },
    Move {
        id: String,
        track: usize,
        at_ms: u64,
    },
    Insert {
        track: usize,
        at_ms: u64,
        start_ms: u64,
        end_ms: u64,
    },
    SetTrack {
        track: usize,
        volume: f32,
    },
    SetValue {
        id: String,
        parameter: Parameter,
        value: f32,
    },
    SetKey {
        id: String,
        parameter: Parameter,
        offset_ms: u64,
        value: f32,
    },
    RemoveKey {
        id: String,
        parameter: Parameter,
        offset_ms: u64,
    },
    Swap {
        id: String,
        right: bool,
    },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Sequence {
    /// Fill a 9:16 canvas instead of using the source aspect ratio.
    #[serde(default)]
    pub vertical: bool,
    #[serde(default, skip_serializing_if = "crate::SubtitleTrack::is_default")]
    pub subtitles: crate::SubtitleTrack,
    pub segments: Vec<Segment>,
    /// Linear gain per lane, 0 to 1.
    pub levels: [f32; TRACKS],
}

impl Sequence {
    /// A sequence with one base-lane segment for the source range.
    pub fn new(start_ms: u64, end_ms: u64) -> Result<Self, CoreError> {
        check_range(start_ms, end_ms, u64::MAX)?;
        if end_ms - start_ms > MAX_TIMELINE_MS {
            return Err(CoreError::validation(
                "Clip exceeds the timeline duration limit",
            ));
        }
        Ok(Self {
            vertical: false,
            subtitles: Default::default(),
            segments: vec![Segment::create(0, 0, start_ms, end_ms)?],
            levels: [1.0; TRACKS],
        })
    }

    /// Check bounds against the source duration. An empty sequence is valid.
    pub fn validate(&self, duration_ms: u64) -> Result<(), CoreError> {
        if self.segments.len() > MAX_SEGMENTS {
            return Err(CoreError::validation(format!(
                "A sequence can have at most {MAX_SEGMENTS} segments"
            )));
        }
        for level in self.levels {
            Parameter::Volume.check(level)?;
        }
        let mut ids = std::collections::HashSet::with_capacity(self.segments.len());
        for segment in &self.segments {
            segment.validate(duration_ms)?;
            if !ids.insert(segment.id.as_str()) {
                return Err(CoreError::validation("Segment IDs must be unique"));
            }
        }
        for track in 0..TRACKS {
            let mut lane: Vec<&Segment> = self
                .segments
                .iter()
                .filter(|segment| segment.track == track)
                .collect();
            lane.sort_by_key(|segment| segment.at_ms);
            for pair in lane.windows(2) {
                if pair[0].timeline_end_ms() > pair[1].at_ms {
                    return Err(CoreError::new(
                        ErrorCode::Conflict,
                        format!(
                            "Track {} already has a segment here. Choose a gap or another track.",
                            track + 1
                        ),
                    ));
                }
            }
        }
        self.subtitles.validate(self.duration_ms())
    }

    /// Edit timeline length: the latest segment end on any lane.
    pub fn duration_ms(&self) -> u64 {
        self.segments
            .iter()
            .map(Segment::timeline_end_ms)
            .max()
            .unwrap_or(0)
    }

    /// Resolve the visible source at a sequence time. At Out and on a reverse
    /// step, use the picture just before the boundary and its exclusive end.
    pub(crate) fn source_at(&self, at: u64, reverse: bool) -> Option<u64> {
        let sample = if reverse || at == self.duration_ms() {
            at.saturating_sub(1)
        } else {
            at
        };
        self.segments
            .iter()
            .filter(|x| (x.at_ms..x.timeline_end_ms()).contains(&sample))
            .max_by_key(|x| x.track)
            .map(|x| x.start_ms + (at - x.at_ms))
    }

    /// Copy a selection into its own sequence, retaining all overlapping
    /// lanes and interpolating parameter curves at the cut points.
    pub(crate) fn extract(&self, start: u64, end: u64) -> Result<Self, CoreError> {
        let mut segments = Vec::new();
        for x in &self.segments {
            if x.at_ms >= end || x.timeline_end_ms() <= start {
                continue;
            }
            let mut part = x.clone();
            if part.at_ms < start {
                part = part.split(start - part.at_ms)?;
            }
            if part.timeline_end_ms() > end {
                part.split(end - part.at_ms)?;
            }
            part.at_ms -= start;
            part.id = random_id()?;
            segments.push(part);
        }
        let mut result = Self {
            vertical: self.vertical,
            subtitles: Default::default(),
            segments,
            levels: self.levels,
        };
        result.subtitles = self.subtitles.window(start, start + result.duration_ms());
        result.validate(u64::MAX)?;
        Ok(result)
    }

    /// Apply one action atomically. On error the sequence does not change.
    pub fn apply(&mut self, action: EditAction, duration_ms: u64) -> Result<(), CoreError> {
        *self = self.edited(action, duration_ms)?;
        Ok(())
    }

    pub(crate) fn edited(&self, action: EditAction, duration_ms: u64) -> Result<Self, CoreError> {
        let mut next = self.clone();
        next.apply_inner(action, duration_ms)?;
        // The CC lane has independent timing. Keep it inside the program.
        let end = next.duration_ms();
        if self
            .subtitles
            .cues
            .last()
            .is_some_and(|cue| cue.end_ms > end)
        {
            next.subtitles = self.subtitles.window(0, end);
        }
        next.validate(duration_ms)?;
        Ok(next)
    }

    fn apply_inner(&mut self, action: EditAction, duration_ms: u64) -> Result<(), CoreError> {
        match action {
            EditAction::SetVertical { vertical } => self.vertical = vertical,
            EditAction::Split { id, at_ms } => {
                let index = self.index(&id)?;
                let segment = &mut self.segments[index];
                let local = at_ms
                    .checked_sub(segment.at_ms)
                    .filter(|local| *local > 0 && *local < segment.duration_ms())
                    .ok_or_else(|| {
                        CoreError::validation("Split position must be inside the segment")
                    })?;
                let right = segment.split(local)?;
                if self.segments.len() >= MAX_SEGMENTS {
                    return Err(CoreError::validation(format!(
                        "A sequence can have at most {MAX_SEGMENTS} segments"
                    )));
                }
                self.segments.insert(index + 1, right);
            }
            EditAction::Delete { id, ripple } => {
                let index = self.index(&id)?;
                let removed = self.segments.remove(index);
                if ripple {
                    let end = removed.timeline_end_ms();
                    let shift = removed.duration_ms();
                    for segment in &mut self.segments {
                        if segment.track == removed.track && segment.at_ms >= end {
                            segment.at_ms -= shift;
                        }
                    }
                }
            }
            EditAction::Move { id, track, at_ms } => {
                check_track(track)?;
                let index = self.index(&id)?;
                let segment = &mut self.segments[index];
                segment.track = track;
                segment.at_ms = at_ms;
            }
            EditAction::Insert {
                track,
                at_ms,
                start_ms,
                end_ms,
            } => {
                check_track(track)?;
                check_range(start_ms, end_ms, duration_ms)?;
                if self.segments.len() >= MAX_SEGMENTS {
                    return Err(CoreError::validation(format!(
                        "A sequence can have at most {MAX_SEGMENTS} segments"
                    )));
                }
                self.segments
                    .push(Segment::create(track, at_ms, start_ms, end_ms)?);
            }
            EditAction::SetTrack { track, volume } => {
                check_track(track)?;
                Parameter::Volume.check(volume)?;
                self.levels[track] = volume;
            }
            EditAction::SetValue {
                id,
                parameter,
                value,
            } => {
                parameter.check(value)?;
                let index = self.index(&id)?;
                let segment = &mut self.segments[index];
                *segment.base_mut(parameter) = value;
                segment.keys_mut(parameter).clear();
            }
            EditAction::SetKey {
                id,
                parameter,
                offset_ms,
                value,
            } => {
                parameter.check(value)?;
                let index = self.index(&id)?;
                let segment = &mut self.segments[index];
                if offset_ms > segment.duration_ms() {
                    return Err(CoreError::validation(
                        "Keyframe offset must be inside the segment",
                    ));
                }
                let keys = segment.keys_mut(parameter);
                match keys.binary_search_by_key(&offset_ms, |key| key.offset_ms) {
                    Ok(found) => keys[found].value = value,
                    Err(position) => {
                        if keys.len() >= MAX_KEYFRAMES {
                            return Err(CoreError::validation(format!(
                                "A {} envelope can have at most {MAX_KEYFRAMES} keyframes",
                                parameter.name()
                            )));
                        }
                        keys.insert(position, Keyframe { offset_ms, value });
                    }
                }
            }
            EditAction::RemoveKey {
                id,
                parameter,
                offset_ms,
            } => {
                let index = self.index(&id)?;
                let keys = self.segments[index].keys_mut(parameter);
                let found = keys
                    .binary_search_by_key(&offset_ms, |key| key.offset_ms)
                    .map_err(|_| CoreError::new(ErrorCode::NotFound, "Keyframe not found"))?;
                keys.remove(found);
            }
            EditAction::Swap { id, right } => {
                let index = self.index(&id)?;
                let track = self.segments[index].track;
                let at = self.segments[index].at_ms;
                let neighbor = self
                    .segments
                    .iter()
                    .enumerate()
                    .filter(|(_, segment)| segment.track == track)
                    .filter(|(_, segment)| {
                        if right {
                            segment.at_ms > at
                        } else {
                            segment.at_ms < at
                        }
                    })
                    .min_by_key(|(_, segment)| {
                        if right {
                            segment.at_ms - at
                        } else {
                            at - segment.at_ms
                        }
                    })
                    .map(|(neighbor, _)| neighbor)
                    .ok_or_else(|| {
                        CoreError::validation("No adjacent segment on this track to swap with")
                    })?;
                let (first, second) = if right {
                    (index, neighbor)
                } else {
                    (neighbor, index)
                };
                // Keep the gap between the pair and the outer edges of the pair.
                let start = self.segments[first].at_ms;
                let gap = self.segments[second]
                    .at_ms
                    .checked_sub(self.segments[first].timeline_end_ms())
                    .ok_or_else(|| CoreError::validation("Segments overlap"))?;
                let second_duration = self.segments[second].duration_ms();
                self.segments[second].at_ms = start;
                self.segments[first].at_ms = start
                    .checked_add(second_duration)
                    .and_then(|value| value.checked_add(gap))
                    .ok_or_else(|| CoreError::validation("Timeline position overflow"))?;
            }
        }
        Ok(())
    }

    fn index(&self, id: &str) -> Result<usize, CoreError> {
        self.segments
            .iter()
            .position(|segment| segment.id == id)
            .ok_or_else(|| CoreError::new(ErrorCode::NotFound, "Segment not found"))
    }
}

fn check_track(track: usize) -> Result<(), CoreError> {
    if track < TRACKS {
        Ok(())
    } else {
        Err(CoreError::validation(format!(
            "Track must be below {TRACKS}"
        )))
    }
}

fn check_range(start_ms: u64, end_ms: u64, duration_ms: u64) -> Result<(), CoreError> {
    if start_ms >= end_ms {
        return Err(CoreError::validation(
            "Segment start must be before its end",
        ));
    }
    if end_ms > duration_ms {
        return Err(CoreError::validation(
            "Segment range must be inside the source",
        ));
    }
    Ok(())
}

fn validate_id(id: &str) -> Result<(), CoreError> {
    let valid = !id.is_empty()
        && id.len() <= MAX_SEGMENT_ID_LEN
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    if valid {
        Ok(())
    } else {
        Err(CoreError::validation(format!(
            "Segment ID must be 1 to {MAX_SEGMENT_ID_LEN} ASCII letters, digits, '-' or '_'"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: u64 = 100_000;

    fn seq() -> Sequence {
        Sequence::new(1_000, 11_000).unwrap()
    }

    fn first_id(sequence: &Sequence) -> String {
        sequence.segments[0].id.clone()
    }

    fn lane(sequence: &Sequence, track: usize) -> Vec<(u64, u64, u64)> {
        let mut lane: Vec<_> = sequence
            .segments
            .iter()
            .filter(|segment| segment.track == track)
            .map(|segment| (segment.at_ms, segment.start_ms, segment.end_ms))
            .collect();
        lane.sort();
        lane
    }

    #[test]
    fn new_and_validate() {
        let sequence = seq();
        assert_eq!(sequence.duration_ms(), 10_000);
        sequence.validate(SOURCE).unwrap();
        assert!(sequence.validate(5_000).is_err());
        assert!(Sequence::new(5, 5).is_err());
        let empty = Sequence {
            vertical: false,
            subtitles: Default::default(),
            segments: Vec::new(),
            levels: [1.0; TRACKS],
        };
        empty.validate(0).unwrap();
        assert_eq!(empty.duration_ms(), 0);
    }

    #[test]
    fn rejects_malicious_values() {
        let mut sequence = seq();
        sequence.levels[1] = f32::NAN;
        assert!(sequence.validate(SOURCE).is_err());

        let mut sequence = seq();
        sequence.segments[0].track = TRACKS;
        assert!(sequence.validate(SOURCE).is_err());

        let mut sequence = seq();
        sequence.segments[0].at_ms = u64::MAX;
        assert!(sequence.validate(SOURCE).is_err());

        let mut sequence = seq();
        sequence.segments[0].zoom = 4.5;
        assert!(sequence.validate(SOURCE).is_err());

        let mut sequence = seq();
        sequence.segments[0].id = "../x".into();
        assert!(sequence.validate(SOURCE).is_err());

        let mut sequence = seq();
        sequence.segments[0].volume_keys = vec![
            Keyframe {
                offset_ms: 5,
                value: 0.5,
            },
            Keyframe {
                offset_ms: 5,
                value: 0.5,
            },
        ];
        assert!(sequence.validate(SOURCE).is_err());

        let mut sequence = seq();
        sequence.segments[0].zoom_keys = vec![Keyframe {
            offset_ms: 10_001,
            value: 2.0,
        }];
        assert!(sequence.validate(SOURCE).is_err());

        let mut sequence = seq();
        let mut copy = sequence.segments[0].clone();
        copy.track = 1;
        sequence.segments.push(copy);
        assert!(sequence.validate(SOURCE).is_err(), "duplicate id");

        let mut sequence = seq();
        let id = first_id(&sequence);
        let before = sequence.clone();
        assert!(
            sequence
                .apply(
                    EditAction::SetValue {
                        id: id.clone(),
                        parameter: Parameter::Volume,
                        value: f32::INFINITY,
                    },
                    SOURCE,
                )
                .is_err()
        );
        assert!(
            sequence
                .apply(
                    EditAction::Move {
                        id,
                        track: 0,
                        at_ms: u64::MAX - 5,
                    },
                    SOURCE,
                )
                .is_err()
        );
        assert!(
            sequence
                .apply(
                    EditAction::Insert {
                        track: 1,
                        at_ms: 0,
                        start_ms: 0,
                        end_ms: SOURCE + 1,
                    },
                    SOURCE,
                )
                .is_err()
        );
        assert_eq!(sequence, before);
    }

    #[test]
    fn value_interpolates_and_holds() {
        let mut segment = seq().segments.remove(0);
        assert_eq!(segment.value(Parameter::Zoom, 500), 1.0);
        segment.zoom_keys = vec![
            Keyframe {
                offset_ms: 1_000,
                value: 1.0,
            },
            Keyframe {
                offset_ms: 3_000,
                value: 3.0,
            },
        ];
        assert_eq!(segment.value(Parameter::Zoom, 0), 1.0);
        assert_eq!(segment.value(Parameter::Zoom, 2_000), 2.0);
        assert_eq!(segment.value(Parameter::Zoom, 3_000), 3.0);
        assert_eq!(segment.value(Parameter::Zoom, 9_000), 3.0);
    }

    #[test]
    fn split_keeps_envelope_continuity() {
        let mut sequence = seq();
        let id = first_id(&sequence);
        for (offset_ms, value) in [(0, 0.0), (4_000, 1.0)] {
            sequence
                .apply(
                    EditAction::SetKey {
                        id: id.clone(),
                        parameter: Parameter::Volume,
                        offset_ms,
                        value,
                    },
                    SOURCE,
                )
                .unwrap();
        }
        let before: Vec<f32> = (0..=10_000)
            .step_by(250)
            .map(|t| sequence.segments[0].value(Parameter::Volume, t))
            .collect();
        sequence
            .apply(
                EditAction::Split {
                    id: id.clone(),
                    at_ms: 1_000,
                },
                SOURCE,
            )
            .unwrap();
        assert_eq!(sequence.segments.len(), 2);
        let left = &sequence.segments[0];
        let right = &sequence.segments[1];
        assert_eq!(left.id, id);
        assert_ne!(right.id, id);
        assert_eq!((left.at_ms, left.start_ms, left.end_ms), (0, 1_000, 2_000));
        assert_eq!(
            (right.at_ms, right.start_ms, right.end_ms),
            (1_000, 2_000, 11_000)
        );
        assert_eq!(
            left.value(Parameter::Volume, 1_000),
            right.value(Parameter::Volume, 0)
        );
        let after: Vec<f32> = (0..=10_000)
            .step_by(250)
            .map(|t| {
                if t <= 1_000 {
                    left.value(Parameter::Volume, t)
                } else {
                    right.value(Parameter::Volume, t - 1_000)
                }
            })
            .collect();
        for (a, b) in before.iter().zip(&after) {
            assert!((a - b).abs() < 1e-6, "{a} != {b}");
        }
        assert!(right.zoom_keys.is_empty());
        assert!(
            sequence
                .apply(EditAction::Split { id, at_ms: 0 }, SOURCE)
                .is_err()
        );
    }

    #[test]
    fn delete_ripples_only_its_lane() {
        let mut sequence = seq();
        let id = first_id(&sequence);
        sequence
            .apply(
                EditAction::Split {
                    id: id.clone(),
                    at_ms: 4_000,
                },
                SOURCE,
            )
            .unwrap();
        sequence
            .apply(
                EditAction::Insert {
                    track: 1,
                    at_ms: 6_000,
                    start_ms: 50_000,
                    end_ms: 51_000,
                },
                SOURCE,
            )
            .unwrap();
        let mut plain = sequence.clone();
        plain
            .apply(
                EditAction::Delete {
                    id: id.clone(),
                    ripple: false,
                },
                SOURCE,
            )
            .unwrap();
        assert_eq!(lane(&plain, 0), vec![(4_000, 5_000, 11_000)]);
        sequence
            .apply(EditAction::Delete { id, ripple: true }, SOURCE)
            .unwrap();
        assert_eq!(lane(&sequence, 0), vec![(0, 5_000, 11_000)]);
        assert_eq!(lane(&sequence, 1), vec![(6_000, 50_000, 51_000)]);
        assert!(
            sequence
                .apply(
                    EditAction::Delete {
                        id: "missing".into(),
                        ripple: true
                    },
                    SOURCE
                )
                .is_err()
        );
    }

    #[test]
    fn move_and_insert_reject_overlap() {
        let mut sequence = seq();
        let id = first_id(&sequence);
        let before = sequence.clone();
        assert!(
            sequence
                .apply(
                    EditAction::Insert {
                        track: 0,
                        at_ms: 9_000,
                        start_ms: 0,
                        end_ms: 2_000
                    },
                    SOURCE,
                )
                .is_err()
        );
        assert_eq!(sequence, before);
        sequence
            .apply(
                EditAction::Insert {
                    track: 0,
                    at_ms: 10_000,
                    start_ms: 0,
                    end_ms: 2_000,
                },
                SOURCE,
            )
            .unwrap();
        assert_eq!(sequence.duration_ms(), 12_000);
        sequence
            .apply(
                EditAction::Move {
                    id: id.clone(),
                    track: 2,
                    at_ms: 500,
                },
                SOURCE,
            )
            .unwrap();
        assert_eq!(lane(&sequence, 2), vec![(500, 1_000, 11_000)]);
        let inserted = sequence.segments[1].id.clone();
        assert!(
            sequence
                .apply(
                    EditAction::Move {
                        id: inserted,
                        track: 2,
                        at_ms: 10_499
                    },
                    SOURCE
                )
                .is_err()
        );
        assert!(
            sequence
                .apply(
                    EditAction::Move {
                        id,
                        track: TRACKS,
                        at_ms: 0
                    },
                    SOURCE
                )
                .is_err()
        );
    }

    #[test]
    fn swap_preserves_gap_and_outer_edges() {
        let mut sequence = Sequence::new(0, 2_000).unwrap();
        let a = first_id(&sequence);
        sequence
            .apply(
                EditAction::Insert {
                    track: 0,
                    at_ms: 2_500,
                    start_ms: 5_000,
                    end_ms: 10_000,
                },
                SOURCE,
            )
            .unwrap();
        sequence
            .apply(
                EditAction::Insert {
                    track: 0,
                    at_ms: 9_000,
                    start_ms: 20_000,
                    end_ms: 21_000,
                },
                SOURCE,
            )
            .unwrap();
        sequence
            .apply(
                EditAction::Swap {
                    id: a.clone(),
                    right: true,
                },
                SOURCE,
            )
            .unwrap();
        assert_eq!(
            lane(&sequence, 0),
            vec![
                (0, 5_000, 10_000),
                (5_500, 0, 2_000),
                (9_000, 20_000, 21_000)
            ]
        );
        sequence
            .apply(
                EditAction::Swap {
                    id: a.clone(),
                    right: false,
                },
                SOURCE,
            )
            .unwrap();
        assert_eq!(
            lane(&sequence, 0),
            vec![
                (0, 0, 2_000),
                (2_500, 5_000, 10_000),
                (9_000, 20_000, 21_000)
            ]
        );
        assert!(
            sequence
                .apply(
                    EditAction::Swap {
                        id: a,
                        right: false
                    },
                    SOURCE
                )
                .is_err()
        );
    }

    #[test]
    fn values_keys_and_levels() {
        let mut sequence = seq();
        let id = first_id(&sequence);
        sequence
            .apply(
                EditAction::SetKey {
                    id: id.clone(),
                    parameter: Parameter::Zoom,
                    offset_ms: 100,
                    value: 2.0,
                },
                SOURCE,
            )
            .unwrap();
        sequence
            .apply(
                EditAction::SetKey {
                    id: id.clone(),
                    parameter: Parameter::Zoom,
                    offset_ms: 100,
                    value: 3.0,
                },
                SOURCE,
            )
            .unwrap();
        assert_eq!(sequence.segments[0].zoom_keys.len(), 1);
        assert_eq!(sequence.segments[0].value(Parameter::Zoom, 0), 3.0);
        assert!(
            sequence
                .apply(
                    EditAction::SetKey {
                        id: id.clone(),
                        parameter: Parameter::Zoom,
                        offset_ms: 10_001,
                        value: 2.0
                    },
                    SOURCE,
                )
                .is_err()
        );
        assert!(
            sequence
                .apply(
                    EditAction::RemoveKey {
                        id: id.clone(),
                        parameter: Parameter::Zoom,
                        offset_ms: 7
                    },
                    SOURCE,
                )
                .is_err()
        );
        sequence
            .apply(
                EditAction::SetValue {
                    id: id.clone(),
                    parameter: Parameter::Zoom,
                    value: 1.5,
                },
                SOURCE,
            )
            .unwrap();
        assert!(sequence.segments[0].zoom_keys.is_empty());
        assert_eq!(sequence.segments[0].value(Parameter::Zoom, 0), 1.5);
        sequence
            .apply(
                EditAction::SetKey {
                    id: id.clone(),
                    parameter: Parameter::Volume,
                    offset_ms: 0,
                    value: 0.5,
                },
                SOURCE,
            )
            .unwrap();
        sequence
            .apply(
                EditAction::RemoveKey {
                    id,
                    parameter: Parameter::Volume,
                    offset_ms: 0,
                },
                SOURCE,
            )
            .unwrap();
        assert!(sequence.segments[0].volume_keys.is_empty());
        sequence
            .apply(
                EditAction::SetTrack {
                    track: 2,
                    volume: 0.25,
                },
                SOURCE,
            )
            .unwrap();
        assert_eq!(sequence.levels, [1.0, 1.0, 0.25]);
        assert!(
            sequence
                .apply(
                    EditAction::SetTrack {
                        track: 3,
                        volume: 0.25
                    },
                    SOURCE
                )
                .is_err()
        );
        assert!(
            sequence
                .apply(
                    EditAction::SetTrack {
                        track: 0,
                        volume: 1.5
                    },
                    SOURCE
                )
                .is_err()
        );
    }

    #[test]
    fn serde_round_trip() {
        let action: EditAction = serde_json::from_str(
            r#"{"op":"set_key","id":"a","parameter":"zoom","offset_ms":5,"value":2.0}"#,
        )
        .unwrap();
        assert_eq!(
            action,
            EditAction::SetKey {
                id: "a".into(),
                parameter: Parameter::Zoom,
                offset_ms: 5,
                value: 2.0
            }
        );
        let json = serde_json::to_string(&EditAction::Swap {
            id: "a".into(),
            right: true,
        })
        .unwrap();
        assert_eq!(json, r#"{"op":"swap","id":"a","right":true}"#);
        let sequence = seq();
        let text = serde_json::to_string(&sequence).unwrap();
        assert_eq!(serde_json::from_str::<Sequence>(&text).unwrap(), sequence);
        assert!(
            serde_json::from_str::<Sequence>(r#"{"segments":[],"levels":[1,1,1],"extra":1}"#)
                .is_err()
        );
    }
}
