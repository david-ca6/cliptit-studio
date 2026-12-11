//! A clip has its own clock. Opening it leaves the source playhead and project intact.
use crate::{CoreError, EditAction, ErrorCode, Sequence, engine::State};
use serde::{Deserialize, Serialize};
use std::{collections::VecDeque, time::Instant};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum EditorCommand {
    Seek { position_ms: u64 },
    Play,
    Pause,
    Apply { action: EditAction },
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
    pub can_undo: bool,
    pub can_redo: bool,
}

pub(crate) struct Session {
    pub status: EditorStatus,
    original: Sequence,
    // None restores an untouched moment without serializing a redundant sequence.
    undo: VecDeque<Option<Sequence>>,
    redo: Vec<Option<Sequence>>,
    clock: Option<(Instant, u64)>,
}

impl Session {
    pub fn tick(&mut self, now: Instant) {
        if let Some((start, position)) = self.clock {
            let ms = position.saturating_add(now.duration_since(start).as_millis() as u64);
            self.status.position_ms = ms.min(self.status.duration_ms);
            if ms >= self.status.duration_ms {
                self.pause();
            }
        }
    }

    fn pause(&mut self) {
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
        Some(
            self.project
                .sequences
                .get(&editor.status.marker_id)
                .unwrap_or(&editor.original),
        )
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
        let original = Sequence::new(marker.start_ms, marker.end_ms)?;
        let duration_ms = self
            .project
            .sequences
            .get(&marker_id)
            .unwrap_or(&original)
            .duration_ms();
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
        let id = &editor.status.marker_id;
        let undoing = matches!(command, EditorCommand::Undo);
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
            EditorCommand::Pause => {
                editor.pause();
                return Ok(());
            }
            EditorCommand::Play => {
                if editor.status.duration_ms == 0 {
                    return Err(CoreError::validation("Add a segment before playback"));
                }
                if editor.status.position_ms == editor.status.duration_ms {
                    editor.status.position_ms = 0;
                }
                editor.status.playing = true;
                editor.clock = Some((Instant::now(), editor.status.position_ms));
                return Ok(());
            }
            EditorCommand::Apply { action } => {
                let next = self
                    .project
                    .sequences
                    .get(id)
                    .unwrap_or(&editor.original)
                    .edited(action, self.project.duration_ms)?;
                editor.redo.clear();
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
        if undoing {
            editor.redo.push(old);
        } else {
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
                                + (segment.zoom_keys.len() + segment.volume_keys.len())
                                    * size_of::<crate::Keyframe>()
                        })
                        .sum()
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
            .unwrap_or(&editor.original)
            .duration_ms();
        editor.status.position_ms = editor.status.position_ms.min(editor.status.duration_ms);
        editor.status.can_undo = !editor.undo.is_empty();
        editor.status.can_redo = !editor.redo.is_empty();
        editor.status.version = self.revision.wrapping_add(1);
        editor.pause();
        self.touch_project();
        Ok(())
    }
}
