//! A clip has its own clock. Opening it leaves the source playhead and project intact.
use crate::{CoreError, EditAction, ErrorCode, Sequence, TimeRange, engine::State};
use serde::{Deserialize, Serialize};
use std::{collections::VecDeque, time::Instant};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum EditorCommand {
    Seek {
        position_ms: u64,
    },
    Play,
    AttachPreview,
    PreviewReady {
        play_id: u64,
    },
    SetRate {
        rate: f64,
    },
    StepFrame {
        direction: i8,
    },
    SetIn,
    SetOut,
    ClearSelection,
    SaveMoment {
        #[serde(default)]
        selection_revision: Option<u64>,
        start_ms: u64,
        end_ms: u64,
        #[serde(default)]
        label: String,
        #[serde(default)]
        color: Option<String>,
    },
    Pause,
    Subtitles {
        action: crate::SubtitleAction,
    },
    Apply {
        action: EditAction,
    },
    Undo,
    Redo,
    Close,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct EditorStatus {
    pub marker_id: String,
    /// Changes on open and every content edit. Transport updates leave it stable.
    pub version: u64,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub playing: bool,
    pub rate: f64,
    pub preview_attached: bool,
    /// Only this playback request can start the clock after decoder warmup.
    pub waiting_for_preview: Option<u64>,
    pub pending_in_ms: Option<u64>,
    pub selection_revision: u64,
    pub selection: Option<TimeRange>,
    pub can_undo: bool,
    pub can_redo: bool,
}

pub(crate) struct Session {
    pub status: EditorStatus,
    original: Option<Sequence>,
    // None restores an untouched moment without serializing a redundant sequence.
    undo: VecDeque<Option<Sequence>>,
    redo: Vec<Option<Sequence>>,
    clock: Option<(Instant, u64)>,
}

impl Session {
    pub fn tick(&mut self, now: Instant) {
        if let Some((start, position)) = self.clock {
            // A missing first frame must never block headless control or a gap.
            if now < start {
                return;
            }
            self.status.waiting_for_preview = None;
            let elapsed =
                (now.duration_since(start).as_secs_f64() * 1000.0 * self.status.rate.abs()) as u64;
            let reverse = self.status.rate < 0.;
            let ms = if reverse {
                position.saturating_sub(elapsed)
            } else {
                position.saturating_add(elapsed)
            };
            self.status.position_ms = ms.min(self.status.duration_ms);
            if (!reverse && ms >= self.status.duration_ms) || (reverse && ms == 0) {
                self.pause();
            }
        }
    }

    fn pause(&mut self) {
        self.status.waiting_for_preview = None;
        self.clock = None;
        self.status.playing = false;
    }
}

fn conflict(message: &str) -> CoreError {
    CoreError::new(ErrorCode::Conflict, message)
}

impl State {
    pub(crate) fn active_sequence(&self) -> Option<&Sequence> {
        let editor = self.editor.as_ref()?;
        self.project
            .sequences
            .get(&editor.status.marker_id)
            .or(editor.original.as_ref())
    }

    pub(crate) fn open_editor(&mut self, marker_id: String) -> Result<(), CoreError> {
        let marker = self
            .project
            .markers
            .iter()
            .find(|m| m.id == marker_id)
            .ok_or_else(|| CoreError::new(ErrorCode::NotFound, "Clip not found"))?;
        if marker.is_point() {
            return Err(CoreError::validation("Select a clip, not a bookmark"));
        }
        let (original, duration_ms) = if let Some(saved) = self.project.sequences.get(&marker_id) {
            (None, saved.duration_ms())
        } else {
            let initial = Sequence::new(marker.start_ms, marker.end_ms)?;
            let duration = initial.duration_ms();
            (Some(initial), duration)
        };
        self.transport.playing = false;
        self.transport.preview_end_ms = None;
        self.transport.seek_revision = self.transport.seek_revision.wrapping_add(1);
        crate::frame_timing::cancel_pending(self);
        self.editor = Some(Session {
            status: EditorStatus {
                marker_id,
                version: self.revision.wrapping_add(1),
                position_ms: 0,
                duration_ms,
                playing: false,
                rate: 1.0,
                preview_attached: false,
                waiting_for_preview: None,
                pending_in_ms: None,
                selection_revision: 0,
                selection: None,
                can_undo: false,
                can_redo: false,
            },
            original,
            undo: VecDeque::new(),
            redo: Vec::new(),
            clock: None,
        });
        Ok(())
    }

    pub(crate) fn run_editor(
        &mut self,
        engine: &crate::Engine,
        command: EditorCommand,
        expected: Option<u64>,
    ) -> Result<(), CoreError> {
        let editor = self
            .editor
            .as_mut()
            .ok_or_else(|| conflict("Open a clip first"))?;
        if expected.is_some_and(|v| v != editor.status.version) {
            return Err(conflict(
                "This edit belongs to an earlier sequence. Try again.",
            ));
        }
        // The source frame index is shared. An old scan must never land
        // after a sequence change, a new seek, or a return to Source.
        if matches!(
            command,
            EditorCommand::Close | EditorCommand::Seek { .. } | EditorCommand::Play
        ) {
            crate::frame_timing::cancel_pending(self);
        }
        let editor = self.editor.as_mut().unwrap();
        let id = &editor.status.marker_id;
        let undoing = matches!(command, EditorCommand::Undo);
        let redoing = matches!(command, EditorCommand::Redo);
        let replacement = match command {
            EditorCommand::Close => {
                self.editor = None;
                return Ok(());
            }
            EditorCommand::Seek { position_ms } => {
                if position_ms > editor.status.duration_ms {
                    return Err(CoreError::validation("Seek exceeds the edited duration"));
                }
                editor.pause();
                editor.status.position_ms = position_ms;
                return Ok(());
            }
            EditorCommand::AttachPreview => {
                editor.status.preview_attached = true;
                return Ok(());
            }
            EditorCommand::PreviewReady { play_id } => {
                if editor.status.waiting_for_preview == Some(play_id) {
                    editor.status.waiting_for_preview = None;
                    editor.clock = Some((Instant::now(), editor.status.position_ms));
                }
                return Ok(());
            }
            EditorCommand::SetRate { rate } => {
                if !rate.is_finite() || !(0.1..=8.0).contains(&rate.abs()) {
                    return Err(CoreError::validation(
                        "Choose a rate between 0.1x and 8x in either direction",
                    ));
                }
                if editor.status.playing
                    && (rate < 0. || editor.status.waiting_for_preview.is_none())
                {
                    editor.status.waiting_for_preview = None;
                    editor.clock = Some((Instant::now(), editor.status.position_ms));
                }
                editor.status.rate = rate;
                return Ok(());
            }
            EditorCommand::StepFrame { direction } => {
                if !matches!(direction, -1 | 1) {
                    return Err(CoreError::validation("Frame direction must be -1 or 1"));
                }
                editor.pause();
                return engine.step_frames_locked(self, i64::from(direction));
            }
            EditorCommand::SetIn => {
                if editor.status.duration_ms == 0 {
                    return Err(CoreError::validation(
                        "Add a segment before marking a range",
                    ));
                }
                editor.status.pending_in_ms = Some(editor.status.position_ms);
                editor.status.selection_revision = self.revision.wrapping_add(1);
                editor.status.selection = None;
                return Ok(());
            }
            EditorCommand::SetOut => {
                let e = &mut editor.status;
                let anchor = e
                    .pending_in_ms
                    .or_else(|| e.selection.map(|r| r.start_ms))
                    .ok_or_else(|| CoreError::validation("Set In before setting Out"))?;
                let now = e.position_ms;
                if anchor == now {
                    return Err(CoreError::validation(
                        "Move the playhead away from In before setting Out",
                    ));
                }
                e.selection_revision = self.revision.wrapping_add(1);
                e.selection = Some(TimeRange {
                    start_ms: now.min(anchor),
                    end_ms: now.max(anchor),
                });
                e.pending_in_ms = None;
                return Ok(());
            }
            EditorCommand::ClearSelection => {
                editor.status.selection = None;
                editor.status.pending_in_ms = None;
                return Ok(());
            }
            EditorCommand::SaveMoment {
                selection_revision,
                start_ms,
                end_ms,
                label,
                color,
            } => {
                let seq = self.active_sequence().unwrap();
                if start_ms > end_ms || end_ms > seq.duration_ms() {
                    return Err(CoreError::validation("Choose a range within the sequence"));
                }
                if start_ms == end_ms {
                    let at = seq.source_at(start_ms, false).ok_or_else(|| {
                        CoreError::validation("Move to a segment before adding a bookmark")
                    })?;
                    self.add_marker(at, at, label, color)?;
                } else {
                    let sub = seq.extract(start_ms, end_ms)?;
                    let first = sub
                        .segments
                        .iter()
                        .map(|x| x.start_ms)
                        .min()
                        .ok_or_else(|| {
                            CoreError::validation("The selection only contains a gap")
                        })?;
                    let last = sub.segments.iter().map(|x| x.end_ms).max().unwrap();
                    self.add_moment(first, last, label, color, Some(sub))?;
                }
                let e = &mut self.editor.as_mut().unwrap().status;
                if selection_revision.is_none_or(|rev| rev == e.selection_revision) {
                    e.pending_in_ms = None;
                    e.selection = None;
                }
                return Ok(());
            }
            EditorCommand::Pause => {
                editor.pause();
                return Ok(());
            }
            EditorCommand::Play => {
                if editor.status.duration_ms == 0 {
                    return Err(CoreError::validation("Add a segment before playback"));
                }
                if editor.status.rate < 0. && editor.status.position_ms == 0 {
                    editor.pause();
                    return Ok(());
                }
                if editor.status.rate > 0. && editor.status.position_ms == editor.status.duration_ms
                {
                    editor.status.position_ms = 0;
                }
                if editor.status.playing {
                    return Ok(());
                }
                editor.status.playing = true;
                // AVPlayer can spend hundreds of milliseconds starting its timebase.
                // Keep the playhead still until the picture advances. Otherwise
                // drift correction can repeatedly restart the seek during warmup.
                let mut start = Instant::now();
                if editor.status.preview_attached && editor.status.rate > 0. {
                    editor.status.waiting_for_preview = Some(self.revision.wrapping_add(1));
                    start += std::time::Duration::from_millis(1200);
                }
                editor.clock = Some((start, editor.status.position_ms));
                return Ok(());
            }
            EditorCommand::Subtitles { action } => {
                let current = self
                    .project
                    .sequences
                    .get(id)
                    .or(editor.original.as_ref())
                    .expect("an open clip has an original or saved sequence");
                let subtitles =
                    current
                        .subtitles
                        .edited(action, current, &self.project.transcript)?;
                if current.subtitles == subtitles {
                    return Ok(());
                }
                let mut next = current.clone();
                next.subtitles = subtitles;
                next.validate(self.project.duration_ms)?;
                Some(next)
            }
            EditorCommand::Apply { action } => {
                let next = self
                    .project
                    .sequences
                    .get(id)
                    .or(editor.original.as_ref())
                    .expect("an open clip has an original or saved sequence")
                    .edited(action, self.project.duration_ms)?;
                Some(next)
            }
            EditorCommand::Undo => editor
                .undo
                .pop_back()
                .ok_or_else(|| conflict("Nothing to undo"))?,
            EditorCommand::Redo => editor
                .redo
                .pop()
                .ok_or_else(|| conflict("Nothing to redo"))?,
        };
        let old = match replacement {
            Some(next) => self.project.sequences.insert(id.clone(), next),
            None => self.project.sequences.remove(id),
        };
        if let Err(error) = self.save_budget.check(&self.project, self.source_revision) {
            let rejected = match old {
                Some(previous) => self.project.sequences.insert(id.clone(), previous),
                None => self.project.sequences.remove(id),
            };
            if undoing {
                editor.undo.push_back(rejected);
            } else if redoing {
                editor.redo.push(rejected);
            }
            return Err(error);
        }
        if undoing {
            editor.redo.push(old);
        } else {
            if !redoing {
                editor.redo.clear();
            }
            editor.undo.push_back(old);
            // Keep at least the last edit. A large sequence should not retain
            // 64 complete copies of all its keys and segment strings.
            let mut remaining = 32 * 1024 * 1024usize;
            let mut keep = 0;
            for entry in editor.undo.iter().rev().take(64) {
                let bytes = entry.as_ref().map_or(0, |seq| {
                    seq.segments
                        .iter()
                        .map(|segment| {
                            size_of::<crate::Segment>()
                                + segment.id.len()
                                + (crate::Parameter::ALL
                                    .iter()
                                    .map(|p| segment.keys(*p).len())
                                    .sum::<usize>())
                                    * size_of::<crate::Keyframe>()
                        })
                        .sum::<usize>()
                        + seq
                            .subtitles
                            .cues
                            .iter()
                            .map(|cue| {
                                size_of::<crate::SubtitleCue>()
                                    + cue.id.len()
                                    + cue.text.len()
                                    + cue
                                        .words
                                        .iter()
                                        .map(|w| size_of::<crate::CaptionWord>() + w.text.len())
                                        .sum::<usize>()
                            })
                            .sum::<usize>()
                });
                if keep > 0 && bytes > remaining {
                    break;
                }
                remaining = remaining.saturating_sub(bytes);
                keep += 1;
            }
            editor.undo.drain(..editor.undo.len() - keep);
        }
        editor.status.duration_ms = self
            .project
            .sequences
            .get(id)
            .or(editor.original.as_ref())
            .expect("an open clip has an original or saved sequence")
            .duration_ms();
        editor.status.position_ms = editor.status.position_ms.min(editor.status.duration_ms);
        editor.status.pending_in_ms = None;
        editor.status.selection = None;
        editor.status.can_undo = !editor.undo.is_empty();
        editor.status.can_redo = !editor.redo.is_empty();
        editor.status.version = self.revision.wrapping_add(1);
        editor.pause();
        // Failed or no-op edits must leave a pending decoded frame step intact.
        crate::frame_timing::cancel_pending(self);
        self.touch_project();
        Ok(())
    }
}
