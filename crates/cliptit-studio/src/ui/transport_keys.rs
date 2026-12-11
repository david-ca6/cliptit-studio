//! Timeline keyboard transport. The shortcuts run only while the timeline (or a
//! control inside it) has focus, so text fields and dialogs keep their keys.
//! Every action goes through core commands.

use super::*;
use std::time::{Duration, Instant};

/// Automation and focus key of the focusable timeline region.
pub(super) const TIMELINE_FOCUS_KEY: &str = "timeline-focus";
/// A Left or Right press held this long becomes half-speed playback.
pub(super) const HOLD_DELAY: Duration = Duration::from_millis(300);
/// Playback rate magnitude while Left or Right is held.
const HOLD_RATE: f64 = 0.5;
/// J and L shuttle speeds. Each repeated press moves to the next one.
const SHUTTLE_SPEEDS: [f64; 4] = [1.0, 2.0, 4.0, 8.0];
/// Shift with Left or Right jumps by this source time.
const SHIFT_JUMP_MS: u64 = 5_000;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Hold {
    /// -1 for Left, 1 for Right.
    direction: i8,
    pressed_at: Instant,
    /// The press became held playback.
    playing: bool,
}

/// Keyboard transport state that the core does not own.
#[derive(Debug, Default)]
pub(super) struct TransportKeys {
    hold: Option<Hold>,
    /// The rate before a J/L shuttle or a held arrow changed it.
    restore_rate: Option<f64>,
}

impl TransportKeys {
    #[cfg(test)]
    pub(super) fn hold_active(&self) -> bool {
        self.hold.is_some()
    }
}

/// Make the timeline a focus target that owns the transport shortcuts. A click
/// anywhere inside the timeline focuses it.
pub(super) fn wrap(timeline: El) -> El {
    col()
        .key(TIMELINE_FOCUS_KEY)
        .label("Timeline. Space play, J K L shuttle, arrows step frames, M marker")
        .w_full()
        .focusable(true)
        .on_key(on_key)
        .on_key_up(on_key_up)
        // Focus may move between controls inside the timeline. Leaving the
        // timeline ends a held press. The root handles window deactivation.
        .on_focus_within_change(|s: &mut State, within, _| {
            if !within {
                release(s);
            }
        })
        .child(timeline)
}

// The same gesture state machine drives either clock. Only the command
// target differs, so held keys, repeats and shuttle speeds cannot diverge.
#[derive(Clone, Copy)]
struct Clock {
    playing: bool,
    position_ms: u64,
    duration_ms: u64,
    rate: f64,
}

fn clock(s: &State) -> Clock {
    if let Some(e) = &s.snapshot.editor {
        Clock {
            playing: e.playing,
            position_ms: e.position_ms,
            duration_ms: e.duration_ms,
            rate: e.rate,
        }
    } else {
        let t = &s.snapshot.transport;
        Clock {
            playing: t.playing,
            position_ms: t.position_ms,
            duration_ms: s.snapshot.project.duration_ms,
            rate: t.rate,
        }
    }
}

fn set_rate(s: &mut State, rate: f64) {
    if s.snapshot.editor.is_some() {
        editor::command(s, cliptit_core::EditorCommand::SetRate { rate });
    } else {
        s.dispatch(json!({"command":"set_rate","rate":rate}));
    }
}

fn play(s: &mut State, playing: bool) {
    if s.snapshot.editor.is_some() {
        editor::command(
            s,
            if playing {
                cliptit_core::EditorCommand::Play
            } else {
                cliptit_core::EditorCommand::Pause
            },
        );
    } else {
        s.dispatch(json!({"command":if playing {"play"}else{"pause"}}));
    }
}

fn jump(s: &mut State, at: u64) {
    if s.snapshot.editor.is_some() {
        editor::seek(s, at);
    } else {
        s.seek(at);
    }
}

fn letter(event: &KeyEvent, wanted: char) -> bool {
    matches!(&event.key, Key::Text(value) if value.len() == 1 && value.eq_ignore_ascii_case(&wanted.to_string()))
}

pub(super) fn on_key(s: &mut State, event: &KeyEvent, tx: &mut Tx) -> bool {
    if s.dialog.is_some() || s.confirm.is_some() {
        return false;
    }
    if event.mods.cmd || event.mods.ctrl || event.mods.alt || event.mods.logo {
        return false;
    }
    // A focused button owns activation. Sliders and the navigator still
    // accept the normal timeline shortcuts.
    if (matches!(&event.key,Key::Text(t) if t==" ") || event.key == Key::Enter)
        && tx.focused().is_some_and(|key| {
            key.starts_with("zoom-")
                || key.starts_with("timeline-marker-")
                || key.starts_with("timeline-search-hit-")
                || key == "timeline-thumbnails-retry"
        })
    {
        return false;
    }
    let editing = s.snapshot.editor.is_some();
    let repeat = tx.key_repeat();
    match &event.key {
        Key::Left | Key::Right => {
            let direction: i8 = if matches!(event.key, Key::Left) {
                -1
            } else {
                1
            };
            if event.mods.shift {
                release(s);
                let position = clock(s).position_ms;
                jump(
                    s,
                    if direction < 0 {
                        position.saturating_sub(SHIFT_JUMP_MS)
                    } else {
                        position.saturating_add(SHIFT_JUMP_MS)
                    },
                );
            } else if !repeat {
                press_arrow(s, direction, Instant::now());
            }
        }
        Key::Text(value) if value == " " => {
            if !repeat {
                toggle_play(s);
            }
        }
        _ if letter(event, 'k') => {
            if !repeat {
                toggle_play(s);
            }
        }
        _ if letter(event, 'j') => {
            if !repeat {
                shuttle(s, -1);
            }
        }
        _ if letter(event, 'l') => {
            if !repeat {
                shuttle(s, 1);
            }
        }
        _ if letter(event, 'm') => {
            if !repeat {
                release(s);
                markers::open_new(s, tx);
            }
        }
        _ if letter(event, 'i') => {
            if !repeat {
                if editing {
                    editor::command(s, cliptit_core::EditorCommand::SetIn);
                } else {
                    s.set_in();
                }
            }
        }
        _ if letter(event, 'o') => {
            if !repeat {
                if editing {
                    editor::command(s, cliptit_core::EditorCommand::SetOut);
                } else {
                    s.mark_range();
                }
            }
        }
        Key::Enter if editing && s.snapshot.editor.as_ref().unwrap().selection.is_some() => {
            if !repeat {
                editor::save_selection(s);
            }
        }
        Key::Enter if !editing && s.snapshot.selection.is_some() => {
            if !repeat {
                s.save_clip(tx);
            }
        }
        Key::Home => jump(s, 0),
        Key::End => jump(s, clock(s).duration_ms),
        Key::Text(value) if editing && matches!(value.as_str(), "+" | "=" | "-") => {
            editor::zoom(s, value != "-")
        }
        Key::Text(value) if value == "+" || value == "=" => timeline::zoom(s, 0.5),
        Key::Text(value) if value == "-" => timeline::zoom(s, 2.0),
        _ => return false,
    }
    true
}

pub(super) fn on_key_up(s: &mut State, event: &KeyEvent, _: &mut Tx) -> bool {
    let direction: i8 = match event.key {
        Key::Left => -1,
        Key::Right => 1,
        _ => return false,
    };
    if s.keys.hold.is_some_and(|hold| hold.direction == direction) {
        release(s);
        return true;
    }
    false
}

/// A Left or Right press steps one frame now. `tick` turns a held press into playback.
pub(super) fn press_arrow(s: &mut State, direction: i8, now: Instant) {
    release(s);
    end_shuttle(s);
    if clock(s).duration_ms == 0 {
        return;
    }
    if s.snapshot.editor.is_some() {
        editor::command(s, cliptit_core::EditorCommand::StepFrame { direction });
    } else {
        s.dispatch(json!({"command":"step_frames","frames":direction}));
    }
    s.keys.hold = Some(Hold {
        direction,
        pressed_at: now,
        playing: false,
    });
}

/// Start held playback once the press lasts `HOLD_DELAY`. Returns how soon the
/// caller should poll again while a press is pending.
pub(super) fn tick(s: &mut State, now: Instant) -> Option<Duration> {
    let hold = s.keys.hold?;
    if hold.playing {
        return None;
    }
    let held = now.saturating_duration_since(hold.pressed_at);
    if held < HOLD_DELAY {
        return Some(HOLD_DELAY - held);
    }
    remember_rate(s);
    let rate = HOLD_RATE * f64::from(hold.direction);
    set_rate(s, rate);
    play(s, true);
    s.keys.hold = Some(Hold {
        playing: true,
        ..hold
    });
    None
}

/// End a held press. Held playback pauses and the earlier rate returns. Safe to
/// call at any time, including on focus loss.
pub(super) fn release(s: &mut State) {
    let Some(hold) = s.keys.hold.take() else {
        return;
    };
    if hold.playing {
        play(s, false);
        end_shuttle(s);
    }
}

fn remember_rate(s: &mut State) {
    if s.keys.restore_rate.is_none() {
        let rate = clock(s).rate;
        s.keys.restore_rate = Some(if rate > 0.0 { rate } else { 1.0 });
    }
}

/// Put back the rate from before a shuttle or hold.
fn end_shuttle(s: &mut State) {
    if let Some(rate) = s.keys.restore_rate.take()
        && (clock(s).rate - rate).abs() > f64::EPSILON
    {
        set_rate(s, rate);
    }
}

/// Space and K: pause, or play forward at the normal rate.
pub(super) fn toggle_play(s: &mut State) {
    let was_playing = clock(s).playing;
    release(s);
    if was_playing {
        play(s, false);
        end_shuttle(s);
        return;
    }
    end_shuttle(s);
    if clock(s).rate < 0.0 {
        set_rate(s, 1.0);
    }
    play(s, true);
}

/// An explicit rate choice overrides the rate remembered by a shuttle.
pub(super) fn cycle_rate(s: &mut State) {
    release(s);
    s.keys.restore_rate = None;
    let rate = clock(s).rate;
    let next = if !(1.0..2.0).contains(&rate) {
        1.0
    } else if rate < 1.5 {
        1.5
    } else {
        2.0
    };
    set_rate(s, next);
}

/// J (`direction` -1) and L (1): play in that direction, or step to the next
/// speed when already playing that way.
pub(super) fn shuttle(s: &mut State, direction: i8) {
    release(s);
    let transport = clock(s);
    if clock(s).duration_ms == 0 || (direction < 0 && transport.position_ms == 0) {
        return;
    }
    let same_way = transport.playing && transport.rate * f64::from(direction) > 0.0;
    let speed = if same_way {
        let current = transport.rate.abs();
        SHUTTLE_SPEEDS
            .into_iter()
            .find(|speed| *speed > current + 1e-9)
            .unwrap_or(SHUTTLE_SPEEDS[0])
    } else {
        SHUTTLE_SPEEDS[0]
    };
    remember_rate(s);
    set_rate(s, speed * f64::from(direction));
    if !clock(s).playing {
        play(s, true);
    }
}
