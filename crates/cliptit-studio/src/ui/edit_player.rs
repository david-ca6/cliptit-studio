//! Multitrack program preview player for the clip editor.
//!
//! Each linked audio/video lane owns an independent Rune video `Player` on the
//! shared source file. The highest active track supplies the zoomed picture
//! inside a black letterboxed frame, and all active tracks mix audio using
//! `track_level * segment_volume`. The editor core owns the master clock.

use super::*;
use cliptit_core::{MAX_ZOOM, MIN_ZOOM, Parameter, Segment, Sequence, TRACKS};
use rune::{Align, SurfaceFit};
use std::time::{Duration, Instant};

/// Maximum time after `AVPlayer` reaches ready state to wait for the first decoded frame.
const PRIME_FRAME_WAIT: Duration = Duration::from_millis(300);
/// Hard cap on paused startup priming when a headless or stalled runtime stays `Loading`.
const PRIME_LOAD_TIMEOUT: Duration = Duration::from_secs(5);
/// Forward timeline delta above which a tick counts as a jump rather than normal playback.
const TIMELINE_JUMP_MS: u64 = 250;
/// Allowed decoder drift from the editor master clock before issuing a corrective seek.
const DRIFT_TOLERANCE_MS: u64 = 150;
/// Allowed offset when resuming playback from pause without forcing a fresh seek.
const RESUME_TOLERANCE_MS: u64 = 60;
/// Allowed offset when pausing playback before snapping the frozen frame to the clock.
const PAUSE_SNAP_TOLERANCE_MS: u64 = 20;
/// Minimum interval between steady-state drift-correction seeks.
const DRIFT_SEEK_COOLDOWN: Duration = Duration::from_millis(250);
/// Time after which an unsettled seek can be retried during playback.
const SEEK_STUCK_TIMEOUT: Duration = Duration::from_millis(600);
/// Max wait while paused scrubbing before superseding an in-flight seek.
const PAUSED_SCRUB_COALESCE: Duration = Duration::from_millis(120);
/// Gains at or below this threshold mute the track player.
const MUTE_EPSILON: f32 = 1e-4;
/// Minimum gain delta required before pushing a volume update to the native player.
const VOLUME_EPSILON: f32 = 0.002;
/// Margin at the end of the source media where `PlayerState::Ended` is expected.
const END_EPSILON_MS: u64 = 50;

const ERROR_COLOR: &str = "#f09b95";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrimeState {
    Idle,
    Active {
        started_at: Instant,
        ready_at: Option<Instant>,
        target_ms: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingSeek {
    target_ms: u64,
    issued_at: Instant,
}

#[derive(Clone, Debug, PartialEq)]
struct TrackTarget {
    source_end_ms: u64,
    /// `start_ms - at_ms`. Invariant across contiguous split boundaries;
    /// changes across non-contiguous cuts, moves, swaps, and edits.
    mapping_offset: i128,
    source_ms: u64,
    zoom: f32,
    gain: f32,
}

#[derive(Clone, Debug, PartialEq)]
struct FramePlan {
    tracks: [Option<TrackTarget>; TRACKS],
    visible_track: Option<usize>,
    visible_zoom: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Rect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct ZoomLayout {
    /// Aspect-preserving frame inside the monitor (black letterbox outside).
    frame: Rect,
    /// Zoomed video rect in `frame`-local coordinates.
    video: Rect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlaySeekDecision {
    None,
    Seek(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PlayAction {
    seek: PlaySeekDecision,
    start_playing: bool,
    clear_pending: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PauseAction {
    pause: bool,
    seek: Option<u64>,
    record_target: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TrackSyncState {
    was_playing: bool,
    prev_timeline_ms: Option<u64>,
    prev_mapping_offset: Option<i128>,
    pending_seek: Option<PendingSeek>,
    last_seek_at: Option<Instant>,
    last_paused_seek_ms: Option<u64>,
}

struct TrackSlot {
    player: Option<Player>,
    waker_attached: bool,
    prime: PrimeState,
    sync: TrackSyncState,
    applied_muted: Option<bool>,
    applied_volume: Option<f32>,
    active: bool,
    error: Option<String>,
}

impl Default for TrackSlot {
    fn default() -> Self {
        Self {
            player: None,
            waker_attached: false,
            prime: PrimeState::Idle,
            sync: TrackSyncState::default(),
            applied_muted: None,
            applied_volume: None,
            active: false,
            error: None,
        }
    }
}

impl TrackSlot {
    fn release(&mut self) {
        if let Some(player) = self.player.take() {
            player.set_muted(true);
            player.set_volume(0.0);
            player.pause();
        }
        self.waker_attached = false;
        self.prime = PrimeState::Idle;
        self.sync = TrackSyncState::default();
        self.applied_muted = None;
        self.applied_volume = None;
        self.active = false;
        self.error = None;
    }

    fn apply_audio(&mut self, gain: f32) {
        let Some(player) = self.player.as_ref() else {
            return;
        };
        let gain = sanitize_gain(gain);
        let muted = gain <= MUTE_EPSILON;
        let volume = if muted { 0.0 } else { gain };
        let volume_changed = match self.applied_volume {
            None => true,
            Some(prev) => {
                (volume == 0.0 && prev != 0.0)
                    || (volume == 1.0 && prev != 1.0)
                    || (volume - prev).abs() >= VOLUME_EPSILON
            }
        };
        if volume_changed {
            player.set_volume(volume);
            self.applied_volume = Some(volume);
        }
        if self.applied_muted != Some(muted) {
            player.set_muted(muted);
            self.applied_muted = Some(muted);
        }
    }

    fn set_inactive(&mut self) {
        self.active = false;
        self.prime = PrimeState::Idle;
        self.sync.was_playing = false;
        self.sync.prev_mapping_offset = None;
        self.sync.prev_timeline_ms = None;
        self.sync.pending_seek = None;
        if let Some(player) = self.player.as_ref()
            && player.is_playing()
        {
            player.pause();
        }
        self.apply_audio(0.0);
    }
}

#[derive(PartialEq)]
pub(super) struct Presentation {
    track: Option<usize>,
    size: Option<(u32, u32)>,
    error: Option<String>,
    pub priming: bool,
}

pub(super) struct EditPlayer {
    source_generation: Option<u64>,
    path: Option<String>,
    tracks: [TrackSlot; TRACKS],
    visible_track: Option<usize>,
    visible_zoom: f32,
    playing: bool,
    intrinsic_size: Option<(u32, u32)>,
    error: Option<String>,
}

impl Default for EditPlayer {
    fn default() -> Self {
        Self {
            source_generation: None,
            path: None,
            tracks: std::array::from_fn(|_| TrackSlot::default()),
            visible_track: None,
            visible_zoom: MIN_ZOOM,
            playing: false,
            intrinsic_size: None,
            error: None,
        }
    }
}

impl Drop for EditPlayer {
    fn drop(&mut self) {
        self.clear();
    }
}

impl EditPlayer {
    pub(super) fn sync(
        &mut self,
        sequence: &Sequence,
        position_ms: u64,
        playing: bool,
        path: Option<&str>,
        generation: u64,
        waker: Option<&Waker>,
    ) {
        let normalized_path = normalize_path(path);
        if self.source_generation != Some(generation) || self.path.as_deref() != normalized_path {
            self.release_players();
            self.source_generation = Some(generation);
            self.path = normalized_path.map(ToOwned::to_owned);
        }

        // At the exclusive end keep the last picture visible for inspection.
        // An actual gap within the edit is still black.
        let position_ms = if playing {
            position_ms
        } else {
            position_ms.min(sequence.duration_ms().saturating_sub(1))
        };
        let plan = evaluate_sequence(sequence, position_ms);
        self.visible_track = plan.visible_track;
        self.visible_zoom = plan.visible_zoom;
        self.playing = playing;

        let Some(media_path) = self.path.clone() else {
            for slot in &mut self.tracks {
                slot.set_inactive();
            }
            self.error = None;
            return;
        };

        let now = Instant::now();
        for track in 0..TRACKS {
            let is_visible = plan.visible_track == Some(track);
            let Some(target) = plan.tracks[track].as_ref() else {
                self.tracks[track].set_inactive();
                continue;
            };

            // While paused, non-visible tracks produce neither picture nor sound.
            // Keep them parked and silent so they do not compete with the visible track.
            if !playing && !is_visible {
                self.tracks[track].set_inactive();
                continue;
            }

            let slot = &mut self.tracks[track];
            slot.active = true;

            let just_opened = slot.player.is_none();
            if just_opened {
                open_track_player(slot, &media_path, target, position_ms, playing, waker, now);
            } else if !slot.waker_attached
                && let Some(wake) = waker
                && let Some(player) = slot.player.as_ref()
            {
                player.set_waker(wake.clone());
                slot.waker_attached = true;
            }

            let Some(player) = slot.player.clone() else {
                continue;
            };

            if let Some(size) = player.natural_size().filter(|&(w, h)| w > 0 && h > 0) {
                self.intrinsic_size = Some(size);
            }

            let state = player.state();
            if let PlayerState::Failed(raw_error) = state {
                slot.prime = PrimeState::Idle;
                slot.sync.was_playing = false;
                slot.sync.pending_seek = None;
                slot.apply_audio(0.0);
                if player.is_playing() {
                    player.pause();
                }
                let message = player::format_preview_error(Some(media_path.as_str()), &raw_error);
                if slot.error.as_deref() != Some(message.as_str()) {
                    slot.error = Some(message);
                }
                continue;
            }
            slot.error = None;

            if just_opened {
                continue;
            }

            if handle_track_priming(slot, &player, target, position_ms, playing, now) {
                continue;
            }

            let player_ms = seconds_to_ms(player.time());
            let media_duration_ms = player
                .duration()
                .filter(|d| d.is_finite() && *d > 0.0)
                .map(seconds_to_ms);

            if playing {
                let action = decide_playing_action(
                    now,
                    position_ms,
                    target,
                    player_ms,
                    media_duration_ms,
                    &state,
                    player.is_playing(),
                    player.is_seeking(),
                    slot.sync,
                );
                if action.clear_pending {
                    slot.sync.pending_seek = None;
                }
                if let PlaySeekDecision::Seek(target_ms) = action.seek {
                    player.seek(ms_to_seconds(target_ms));
                    slot.sync.pending_seek = Some(PendingSeek {
                        target_ms,
                        issued_at: now,
                    });
                    slot.sync.last_seek_at = Some(now);
                }
                slot.apply_audio(target.gain);
                if action.start_playing {
                    player.play();
                }
                slot.sync.was_playing = true;
                slot.sync.prev_timeline_ms = Some(position_ms);
                slot.sync.prev_mapping_offset = Some(target.mapping_offset);
                slot.sync.last_paused_seek_ms = None;
            } else {
                let action = decide_paused_action(
                    now,
                    target.source_ms,
                    player_ms,
                    media_duration_ms,
                    player.is_playing(),
                    player.is_seeking(),
                    slot.sync,
                );
                slot.apply_audio(0.0);
                if action.pause {
                    player.pause();
                }
                if let Some(target_ms) = action.seek {
                    player.seek(ms_to_seconds(target_ms));
                    slot.sync.last_seek_at = Some(now);
                    slot.sync.last_paused_seek_ms = Some(target_ms);
                } else if action.record_target {
                    slot.sync.last_paused_seek_ms = Some(target.source_ms);
                }
                slot.sync.was_playing = false;
                slot.sync.prev_timeline_ms = Some(position_ms);
                slot.sync.prev_mapping_offset = Some(target.mapping_offset);
                slot.sync.pending_seek = None;
            }
        }

        self.error = self
            .visible_track
            .and_then(|track| self.tracks[track].error.clone())
            .or_else(|| {
                self.tracks
                    .iter()
                    .filter(|slot| slot.active)
                    .find_map(|slot| slot.error.clone())
            });
    }

    pub(super) fn presentation(&self) -> Presentation {
        Presentation {
            track: self.visible_track,
            size: self.intrinsic_size,
            error: self.error.clone(),
            priming: self
                .tracks
                .iter()
                .any(|slot| slot.prime != PrimeState::Idle),
        }
    }

    pub(super) fn clear(&mut self) {
        self.release_players();
        self.source_generation = None;
        self.path = None;
        self.visible_track = None;
        self.visible_zoom = MIN_ZOOM;
        self.playing = false;
    }

    pub(super) fn view(&self, width: f32, height: f32) -> El {
        let width = sanitize_extent(width);
        let height = sanitize_extent(height);
        let mut root = el()
            .key("edit-program-viewer")
            .w(width)
            .h(height)
            .fill(Color::BLACK)
            .clip_soft(0.0);

        if width <= 0.0 || height <= 0.0 {
            return root;
        }

        if let Some(error) = self.error.as_deref() {
            return root.child(error_overlay(error, width, height));
        }

        if self.path.is_none() {
            return root.child(offline_overlay(self.visible_track.is_some(), width, height));
        }

        // Mount non-visible active playing tracks behind an opaque black backdrop
        // so Rune pulls their video surfaces and drives their native audio output.
        let mut mounted_backing = false;
        if self.playing {
            let backing_w = width.min(1.0);
            let backing_h = height.min(1.0);
            for (track, slot) in self.tracks.iter().enumerate() {
                if Some(track) == self.visible_track || !slot.active || slot.error.is_some() {
                    continue;
                }
                if let Some(player) = slot.player.as_ref() {
                    root = root.child(
                        el().key(format!("edit-track-audio-{track}"))
                            .w(backing_w)
                            .h(backing_h)
                            .absolute(0.0, 0.0)
                            .video(player, SurfaceFit::Fit),
                    );
                    mounted_backing = true;
                }
            }
        }

        if mounted_backing {
            root = root.child(
                el().key("edit-letterbox-bg")
                    .w(width)
                    .h(height)
                    .absolute(0.0, 0.0)
                    .fill(Color::BLACK),
            );
        }

        if let Some(track) = self.visible_track
            && let Some(player) = self.tracks[track].player.as_ref()
            && self.tracks[track].error.is_none()
        {
            let intrinsic = player
                .natural_size()
                .filter(|&(w, h)| w > 0 && h > 0)
                .or(self.intrinsic_size);
            let layout = compute_zoom_layout(width, height, intrinsic, self.visible_zoom);
            if layout.frame.w > 0.0 && layout.frame.h > 0.0 {
                let frame = el()
                    .key("edit-program-frame")
                    .w(layout.frame.w)
                    .h(layout.frame.h)
                    .absolute(layout.frame.x, layout.frame.y)
                    .fill(Color::BLACK)
                    .clip_soft(0.0)
                    .child(
                        el().key(format!("edit-program-video-{track}"))
                            .w(layout.video.w)
                            .h(layout.video.h)
                            .absolute(layout.video.x, layout.video.y)
                            .video(player, SurfaceFit::Fit),
                    );
                root = root.child(frame);
            }
        }

        root
    }

    fn release_players(&mut self) {
        for slot in &mut self.tracks {
            slot.release();
        }
        self.intrinsic_size = None;
        self.error = None;
    }
}

fn open_track_player(
    slot: &mut TrackSlot,
    path: &str,
    target: &TrackTarget,
    position_ms: u64,
    playing: bool,
    waker: Option<&Waker>,
    now: Instant,
) {
    let player = Player::file(path);
    player.set_looping(false);
    player.set_rate(1.0);
    if let Some(wake) = waker {
        player.set_waker(wake.clone());
        slot.waker_attached = true;
    } else {
        slot.waker_attached = false;
    }
    slot.applied_muted = None;
    slot.applied_volume = None;
    slot.error = None;

    if playing {
        slot.prime = PrimeState::Idle;
        slot.player = Some(player.clone());
        slot.apply_audio(target.gain);
        if target.source_ms > 0 {
            player.seek(ms_to_seconds(target.source_ms));
            slot.sync.pending_seek = Some(PendingSeek {
                target_ms: target.source_ms,
                issued_at: now,
            });
            slot.sync.last_seek_at = Some(now);
        } else {
            slot.sync.pending_seek = None;
            slot.sync.last_seek_at = None;
        }
        player.play();
        slot.sync.was_playing = true;
        slot.sync.prev_timeline_ms = Some(position_ms);
        slot.sync.prev_mapping_offset = Some(target.mapping_offset);
        slot.sync.last_paused_seek_ms = None;
    } else {
        // Start a muted live AVPlayer on paused open instead of letting Rune
        // take its zero-tolerance macOS poster path, which can fail on VODs
        // with a leading empty edit list.
        slot.player = Some(player.clone());
        slot.apply_audio(0.0);
        if target.source_ms > 0 {
            player.seek(ms_to_seconds(target.source_ms));
        }
        player.play();
        slot.prime = PrimeState::Active {
            started_at: now,
            ready_at: None,
            target_ms: target.source_ms,
        };
    }
}

fn handle_track_priming(
    slot: &mut TrackSlot,
    player: &Player,
    target: &TrackTarget,
    position_ms: u64,
    playing: bool,
    now: Instant,
) -> bool {
    let PrimeState::Active {
        started_at,
        mut ready_at,
        mut target_ms,
    } = slot.prime
    else {
        return false;
    };

    if playing {
        // Priming ran muted; snap back to the requested source timestamp before
        // unmuting and handing control to normal playback.
        player.seek(ms_to_seconds(target.source_ms));
        slot.prime = PrimeState::Idle;
        slot.apply_audio(target.gain);
        if !player.is_playing() {
            player.play();
        }
        slot.sync.was_playing = true;
        slot.sync.prev_timeline_ms = Some(position_ms);
        slot.sync.prev_mapping_offset = Some(target.mapping_offset);
        slot.sync.pending_seek = Some(PendingSeek {
            target_ms: target.source_ms,
            issued_at: now,
        });
        slot.sync.last_seek_at = Some(now);
        slot.sync.last_paused_seek_ms = None;
        return true;
    }

    let target_changed = target_ms != target.source_ms;
    if target_changed {
        target_ms = target.source_ms;
        player.seek(ms_to_seconds(target_ms));
        ready_at = None;
    }

    let state = player.state();
    let ready = !matches!(state, PlayerState::Loading);
    if ready {
        let since_ready = *ready_at.get_or_insert(now);
        let frame_landed =
            !target_changed && !player.is_seeking() && player.presented_time().is_some();
        let ended = matches!(state, PlayerState::Ended);
        if frame_landed
            || ended
            || now.saturating_duration_since(since_ready) >= PRIME_FRAME_WAIT
            || now.saturating_duration_since(started_at) >= PRIME_LOAD_TIMEOUT
        {
            finish_track_priming_paused(
                slot,
                player,
                target_ms,
                position_ms,
                target.mapping_offset,
                now,
            );
            return true;
        }
    } else if now.saturating_duration_since(started_at) >= PRIME_LOAD_TIMEOUT {
        finish_track_priming_paused(
            slot,
            player,
            target_ms,
            position_ms,
            target.mapping_offset,
            now,
        );
        return true;
    }

    slot.prime = PrimeState::Active {
        started_at,
        ready_at,
        target_ms,
    };
    true
}

fn finish_track_priming_paused(
    slot: &mut TrackSlot,
    player: &Player,
    target_ms: u64,
    position_ms: u64,
    mapping_offset: i128,
    now: Instant,
) {
    slot.prime = PrimeState::Idle;
    slot.apply_audio(0.0);
    player.pause();
    player.seek(ms_to_seconds(target_ms));
    slot.sync.was_playing = false;
    slot.sync.prev_timeline_ms = Some(position_ms);
    slot.sync.prev_mapping_offset = Some(mapping_offset);
    slot.sync.pending_seek = None;
    slot.sync.last_seek_at = Some(now);
    slot.sync.last_paused_seek_ms = Some(target_ms);
}

fn error_overlay(error: &str, width: f32, height: f32) -> El {
    let text_w = (width - 48.0).max(1.0);
    let body_w = (width - 64.0).max(1.0);
    col()
        .w(width)
        .h(height)
        .center()
        .px(24.0)
        .gap(10.0)
        .child(
            mono("PROGRAM MONITOR / PREVIEW UNAVAILABLE", 9.0, ERROR_COLOR)
                .font(TextStyle::new(9.0, 600.0).mono().tracking(1.0))
                .wrap_anywhere()
                .w(text_w)
                .align(Align::Center),
        )
        .child(
            label("Video preview could not open", 16.0, INK)
                .font(TextStyle::new(16.0, 520.0))
                .wrap_anywhere()
                .w(text_w)
                .align(Align::Center),
        )
        .child(
            label(error, 11.0, MUTED)
                .key("edit-preview-error")
                .wrap_anywhere()
                .w(body_w)
                .align(Align::Center),
        )
}

fn offline_overlay(has_active_segment: bool, width: f32, height: f32) -> El {
    let text_w = (width - 48.0).max(1.0);
    let detail = if has_active_segment {
        "Demo or offline source. Import a video to preview picture and audio."
    } else {
        "No video file is attached to this project."
    };
    col()
        .w(width)
        .h(height)
        .center()
        .px(24.0)
        .gap(8.0)
        .child(
            mono("PROGRAM MONITOR / PICTURE OFFLINE", 9.0, AMBER)
                .font(TextStyle::new(9.0, 600.0).mono().tracking(1.0))
                .wrap_anywhere()
                .w(text_w)
                .align(Align::Center),
        )
        .child(
            label(detail, 11.0, MUTED)
                .key("edit-no-media")
                .wrap_anywhere()
                .w(text_w)
                .align(Align::Center),
        )
}

fn normalize_path(path: Option<&str>) -> Option<&str> {
    path.filter(|value| !value.is_empty())
}

fn sanitize_extent(value: f32) -> f32 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

fn sanitize_zoom(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(MIN_ZOOM, MAX_ZOOM)
    } else {
        MIN_ZOOM
    }
}

fn sanitize_gain(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn effective_gain(track_level: f32, segment_volume: f32) -> f32 {
    (sanitize_gain(track_level) * sanitize_gain(segment_volume)).clamp(0.0, 1.0)
}

fn ms_to_seconds(ms: u64) -> f64 {
    ms as f64 / 1_000.0
}

fn seconds_to_ms(seconds: f64) -> u64 {
    if seconds.is_finite() && seconds > 0.0 {
        (seconds * 1_000.0).round() as u64
    } else {
        0
    }
}

fn clamp_to_media_duration(target_ms: u64, media_duration_ms: Option<u64>) -> u64 {
    media_duration_ms.map_or(target_ms, |duration| target_ms.min(duration))
}

/// Resolve active segments on all linked lanes at `position_ms`.
///
/// Segments are half-open `[at_ms, at_ms + duration_ms)`. The highest active
/// lane index supplies the visible picture and zoom; all active lanes supply
/// audio at `levels[track] * segment.value(Parameter::Volume, offset_ms)`.
fn evaluate_sequence(sequence: &Sequence, position_ms: u64) -> FramePlan {
    let mut tracks: [Option<TrackTarget>; TRACKS] = std::array::from_fn(|_| None);
    let mut track_at: [u64; TRACKS] = [0; TRACKS];

    for segment in &sequence.segments {
        if segment.track >= TRACKS {
            continue;
        }
        let Some((offset_ms, source_ms)) = segment_sample_at(segment, position_ms) else {
            continue;
        };
        // Validated sequences never overlap on one lane. If an unvalidated
        // sequence overlaps, deterministically pick the segment starting latest.
        if tracks[segment.track].is_some() && segment.at_ms < track_at[segment.track] {
            continue;
        }
        track_at[segment.track] = segment.at_ms;
        tracks[segment.track] = Some(TrackTarget {
            source_end_ms: segment.end_ms,
            mapping_offset: i128::from(segment.start_ms) - i128::from(segment.at_ms),
            source_ms,
            zoom: sanitize_zoom(segment.value(Parameter::Zoom, offset_ms)),
            gain: effective_gain(
                sequence.levels[segment.track],
                segment.value(Parameter::Volume, offset_ms),
            ),
        });
    }

    let visible_track = (0..TRACKS).rev().find(|&track| tracks[track].is_some());
    let visible_zoom = visible_track
        .and_then(|track| tracks[track].as_ref())
        .map_or(MIN_ZOOM, |target| target.zoom);

    FramePlan {
        tracks,
        visible_track,
        visible_zoom,
    }
}

fn segment_sample_at(segment: &Segment, position_ms: u64) -> Option<(u64, u64)> {
    let duration = segment.duration_ms();
    if duration == 0 {
        return None;
    }
    let end = segment.at_ms.saturating_add(duration);
    if position_ms < segment.at_ms || position_ms >= end {
        return None;
    }
    let offset_ms = position_ms - segment.at_ms;
    let source_ms = segment.start_ms.saturating_add(offset_ms);
    Some((offset_ms, source_ms))
}

/// Compute the aspect-preserving letterboxed frame and centered zoomed video
/// rectangle inside a `(view_w, view_h)` monitor.
fn compute_zoom_layout(
    view_w: f32,
    view_h: f32,
    intrinsic: Option<(u32, u32)>,
    zoom: f32,
) -> ZoomLayout {
    let view_w = sanitize_extent(view_w);
    let view_h = sanitize_extent(view_h);
    let zoom = sanitize_zoom(zoom);

    if view_w <= 0.0 || view_h <= 0.0 {
        let zero = Rect {
            x: 0.0,
            y: 0.0,
            w: 0.0,
            h: 0.0,
        };
        return ZoomLayout {
            frame: zero,
            video: zero,
        };
    }

    let frame = match intrinsic.filter(|&(w, h)| w > 0 && h > 0) {
        Some((iw, ih)) => {
            let iw = iw as f32;
            let ih = ih as f32;
            let scale = (view_w / iw).min(view_h / ih);
            let fw = (iw * scale).min(view_w);
            let fh = (ih * scale).min(view_h);
            Rect {
                x: (view_w - fw) * 0.5,
                y: (view_h - fh) * 0.5,
                w: fw,
                h: fh,
            }
        }
        None => Rect {
            x: 0.0,
            y: 0.0,
            w: view_w,
            h: view_h,
        },
    };

    let vw = frame.w * zoom;
    let vh = frame.h * zoom;
    let video = Rect {
        x: (frame.w - vw) * 0.5,
        y: (frame.h - vh) * 0.5,
        w: vw,
        h: vh,
    };

    ZoomLayout { frame, video }
}

#[allow(clippy::too_many_arguments)]
fn decide_playing_action(
    now: Instant,
    position_ms: u64,
    target: &TrackTarget,
    player_ms: u64,
    media_duration_ms: Option<u64>,
    player_state: &PlayerState,
    is_playing: bool,
    is_seeking: bool,
    sync: TrackSyncState,
) -> PlayAction {
    let effective_target = clamp_to_media_duration(target.source_ms, media_duration_ms);
    let at_media_end = media_duration_ms
        .is_some_and(|duration| target.source_ms.saturating_add(END_EPSILON_MS) >= duration);
    let ended = matches!(player_state, PlayerState::Ended);
    let loading = matches!(player_state, PlayerState::Loading);

    let mut clear_pending = false;
    let mut pending = sync.pending_seek;
    if let Some(in_flight) = pending {
        let elapsed = now.saturating_duration_since(in_flight.issued_at);
        let close_enough =
            !is_seeking && player_ms.abs_diff(effective_target) <= DRIFT_TOLERANCE_MS;
        let cooled_down = !is_seeking && elapsed >= DRIFT_SEEK_COOLDOWN;
        let stuck = elapsed >= SEEK_STUCK_TIMEOUT;
        if close_enough || cooled_down || stuck {
            pending = None;
            clear_pending = true;
        }
    }

    if !sync.was_playing {
        // Starting playback from pause or entering a segment from a gap.
        let already_aligned = !is_seeking
            && !ended
            && !loading
            && pending.is_none()
            && player_ms.abs_diff(effective_target) <= RESUME_TOLERANCE_MS;
        let seek = if already_aligned {
            PlaySeekDecision::None
        } else {
            PlaySeekDecision::Seek(target.source_ms)
        };
        let start_playing =
            !is_playing && !(ended && at_media_end && matches!(seek, PlaySeekDecision::None));
        return PlayAction {
            seek,
            start_playing,
            clear_pending,
        };
    }

    let timeline_jumped = sync.prev_timeline_ms.is_none_or(|prev| {
        position_ms < prev || position_ms.saturating_sub(prev) > TIMELINE_JUMP_MS
    });
    let mapping_changed = sync.prev_mapping_offset != Some(target.mapping_offset);

    if timeline_jumped || mapping_changed {
        return PlayAction {
            seek: PlaySeekDecision::Seek(target.source_ms),
            start_playing: !is_playing,
            clear_pending: true,
        };
    }

    if ended {
        if !at_media_end {
            return PlayAction {
                seek: PlaySeekDecision::Seek(target.source_ms),
                start_playing: true,
                clear_pending: true,
            };
        }
        return PlayAction {
            seek: PlaySeekDecision::None,
            start_playing: false,
            clear_pending,
        };
    }

    let cooldown_ok = sync
        .last_seek_at
        .is_none_or(|last| now.saturating_duration_since(last) >= DRIFT_SEEK_COOLDOWN);
    let drift = player_ms.abs_diff(effective_target);
    let drifted =
        pending.is_none() && !is_seeking && !loading && cooldown_ok && drift > DRIFT_TOLERANCE_MS;
    let seek_stuck = is_seeking
        && sync.pending_seek.is_some_and(|in_flight| {
            now.saturating_duration_since(in_flight.issued_at) >= SEEK_STUCK_TIMEOUT
        });
    // A long-GOP seek can finish hundreds of milliseconds behind the
    // moving clock. Use that measured lag once on the correction. Repeating
    // the old request at the current time would incur the same lag on every
    // seek. Never predict across a cut or advance a seek that is still pending.
    let seek = if drifted && player_ms < effective_target && sync.pending_seek.is_some() {
        let lead = drift.min(SEEK_STUCK_TIMEOUT.as_millis() as u64);
        PlaySeekDecision::Seek(
            (target.source_ms + lead).min(target.source_end_ms.saturating_sub(1)),
        )
    } else if drifted || seek_stuck {
        PlaySeekDecision::Seek(target.source_ms)
    } else {
        PlaySeekDecision::None
    };

    PlayAction {
        seek,
        start_playing: !is_playing,
        clear_pending,
    }
}

fn decide_paused_action(
    now: Instant,
    target_source_ms: u64,
    player_ms: u64,
    media_duration_ms: Option<u64>,
    is_playing: bool,
    is_seeking: bool,
    sync: TrackSyncState,
) -> PauseAction {
    let effective_target = clamp_to_media_duration(target_source_ms, media_duration_ms);

    if sync.was_playing {
        let needs_snap = player_ms.abs_diff(effective_target) > PAUSE_SNAP_TOLERANCE_MS;
        return PauseAction {
            pause: is_playing,
            seek: needs_snap.then_some(target_source_ms),
            record_target: true,
        };
    }

    if sync.last_paused_seek_ms == Some(target_source_ms) {
        return PauseAction {
            pause: is_playing,
            seek: None,
            record_target: false,
        };
    }

    let coalesce_elapsed = sync
        .last_seek_at
        .is_none_or(|last| now.saturating_duration_since(last) >= PAUSED_SCRUB_COALESCE);
    if !is_seeking || coalesce_elapsed {
        PauseAction {
            pause: is_playing,
            seek: Some(target_source_ms),
            record_target: true,
        }
    } else {
        PauseAction {
            pause: is_playing,
            seek: None,
            record_target: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cliptit_core::Keyframe;

    fn make_segment(id: &str, track: usize, at_ms: u64, start_ms: u64, end_ms: u64) -> Segment {
        Segment {
            id: id.into(),
            track,
            at_ms,
            start_ms,
            end_ms,
            zoom: 1.0,
            volume: 1.0,
            zoom_keys: Vec::new(),
            volume_keys: Vec::new(),
        }
    }

    #[test]
    fn simultaneous_players_apply_per_track_and_animated_segment_gains() {
        let mut base = make_segment("base", 0, 0, 0, 3000);
        base.volume_keys = vec![
            Keyframe {
                offset_ms: 0,
                value: 0.0,
            },
            Keyframe {
                offset_ms: 2000,
                value: 1.0,
            },
        ];
        let mut overlay = make_segment("overlay", 1, 0, 5000, 7000);
        overlay.volume = 0.5;
        let seq = Sequence {
            segments: vec![base, overlay],
            levels: [0.5, 0.25, 1.0],
        };
        let mut monitor = EditPlayer::default();
        monitor.sync(&seq, 1000, true, Some("demo.mp4"), 1, None);
        let lower = monitor.tracks[0].player.clone().unwrap();
        let upper = monitor.tracks[1].player.clone().unwrap();
        assert!(!lower.muted() && !upper.muted());
        assert_eq!(lower.volume(), 0.25);
        assert_eq!(upper.volume(), 0.125);
        monitor.sync(&seq, 2000, true, Some("demo.mp4"), 1, None);
        assert!(upper.muted());
        assert_eq!(lower.volume(), 0.5);
        monitor.sync(&seq, 3000, false, Some("demo.mp4"), 1, None);
        assert_eq!(monitor.visible_track, Some(0));
        assert!(lower.muted());
    }

    #[test]
    fn evaluate_selects_highest_track_for_video_and_mixes_all_active_audio() {
        let mut bottom = make_segment("s0", 0, 0, 10_000, 20_000);
        bottom.zoom = 1.5;
        bottom.volume_keys = vec![
            Keyframe {
                offset_ms: 0,
                value: 0.2,
            },
            Keyframe {
                offset_ms: 4_000,
                value: 1.0,
            },
        ];
        let mut middle = make_segment("s1", 1, 1_000, 30_000, 35_000);
        middle.zoom = 2.0;
        middle.volume = 0.5;
        let mut top = make_segment("s2", 2, 1_500, 50_000, 52_000);
        top.zoom_keys = vec![
            Keyframe {
                offset_ms: 0,
                value: 1.0,
            },
            Keyframe {
                offset_ms: 2_000,
                value: 3.0,
            },
        ];
        top.volume = 0.8;

        let sequence = Sequence {
            segments: vec![bottom, middle, top],
            levels: [0.5, 0.8, 0.25],
        };

        // At 500 ms: only track 0 is active.
        let plan = evaluate_sequence(&sequence, 500);
        assert_eq!(plan.visible_track, Some(0));
        assert!((plan.visible_zoom - 1.5).abs() < 1e-6);
        assert!(plan.tracks[1].is_none());
        assert!(plan.tracks[2].is_none());
        let t0 = plan.tracks[0].as_ref().unwrap();
        assert_eq!(t0.source_ms, 10_500);
        // Track 0 volume at 500 ms: 0.2 + (0.8 * 500/4000) = 0.3; * level 0.5 = 0.15.
        assert!((t0.gain - 0.15).abs() < 1e-5);

        // At 2_500 ms: all three tracks are active; track 2 supplies picture & zoom.
        let plan = evaluate_sequence(&sequence, 2_500);
        assert_eq!(plan.visible_track, Some(2));
        // Track 2 local offset is 1_000 ms -> midpoint between 1.0 and 3.0 = 2.0.
        assert!((plan.visible_zoom - 2.0).abs() < 1e-5);
        assert_eq!(plan.tracks[0].as_ref().unwrap().source_ms, 12_500);
        assert_eq!(plan.tracks[1].as_ref().unwrap().source_ms, 31_500);
        assert_eq!(plan.tracks[2].as_ref().unwrap().source_ms, 51_000);
        // Track 0: seg vol at 2500 = 0.2 + 0.8*(2500/4000) = 0.7; * 0.5 = 0.35.
        assert!((plan.tracks[0].as_ref().unwrap().gain - 0.35).abs() < 1e-5);
        // Track 1: 0.5 * 0.8 = 0.4.
        assert!((plan.tracks[1].as_ref().unwrap().gain - 0.4).abs() < 1e-5);
        // Track 2: 0.8 * 0.25 = 0.2.
        assert!((plan.tracks[2].as_ref().unwrap().gain - 0.2).abs() < 1e-5);

        // At 3_500 ms: track 2 ended (half-open at 3_500), track 1 takes over video.
        let plan = evaluate_sequence(&sequence, 3_500);
        assert_eq!(plan.visible_track, Some(1));
        assert!((plan.visible_zoom - 2.0).abs() < 1e-5);
        assert!(plan.tracks[2].is_none());

        // Past end of all segments: gap returns black (no active tracks).
        let plan = evaluate_sequence(&sequence, 10_000);
        assert_eq!(plan.visible_track, None);
        assert!(plan.tracks.iter().all(Option::is_none));
    }

    #[test]
    fn zoom_layout_preserves_intrinsic_aspect_letterboxes_and_centers_crop() {
        // 16:9 video inside a 4:3 monitor (800 x 600).
        let layout_1x = compute_zoom_layout(800.0, 600.0, Some((1920, 1080)), 1.0);
        assert!((layout_1x.frame.w - 800.0).abs() < 1e-3);
        assert!((layout_1x.frame.h - 450.0).abs() < 1e-3);
        assert!((layout_1x.frame.x - 0.0).abs() < 1e-3);
        assert!((layout_1x.frame.y - 75.0).abs() < 1e-3);
        assert!((layout_1x.video.x - 0.0).abs() < 1e-3);
        assert!((layout_1x.video.y - 0.0).abs() < 1e-3);
        assert!((layout_1x.video.w - 800.0).abs() < 1e-3);
        assert!((layout_1x.video.h - 450.0).abs() < 1e-3);

        // At 2x zoom, the clipped frame stays 800x450 (preserving black bars),
        // while the inner video doubles and stays centered inside the frame.
        let layout_2x = compute_zoom_layout(800.0, 600.0, Some((1920, 1080)), 2.0);
        assert_eq!(layout_2x.frame, layout_1x.frame);
        assert!((layout_2x.video.w - 1600.0).abs() < 1e-3);
        assert!((layout_2x.video.h - 900.0).abs() < 1e-3);
        assert!((layout_2x.video.x - (-400.0)).abs() < 1e-3);
        assert!((layout_2x.video.y - (-225.0)).abs() < 1e-3);
        // Video center matches frame center.
        let center_x = layout_2x.video.x + layout_2x.video.w * 0.5;
        let center_y = layout_2x.video.y + layout_2x.video.h * 0.5;
        assert!((center_x - layout_2x.frame.w * 0.5).abs() < 1e-3);
        assert!((center_y - layout_2x.frame.h * 0.5).abs() < 1e-3);

        // Tall 9:16 video inside 800x600 monitor pillarboxes horizontally.
        let portrait = compute_zoom_layout(800.0, 600.0, Some((1080, 1920)), 1.5);
        assert!((portrait.frame.h - 600.0).abs() < 1e-3);
        assert!((portrait.frame.w - 337.5).abs() < 1e-3);
        assert!((portrait.frame.x - 231.25).abs() < 1e-3);
        assert!((portrait.frame.y - 0.0).abs() < 1e-3);

        // Unknown intrinsic dimensions fall back to the monitor box and clamp invalid zoom.
        let fallback = compute_zoom_layout(640.0, 360.0, None, f32::NAN);
        assert_eq!(
            fallback.frame,
            Rect {
                x: 0.0,
                y: 0.0,
                w: 640.0,
                h: 360.0
            }
        );
        assert_eq!(
            fallback.video,
            Rect {
                x: 0.0,
                y: 0.0,
                w: 640.0,
                h: 360.0
            }
        );
    }

    #[test]
    fn contiguous_split_boundary_does_not_seek_while_playing() {
        let now = Instant::now();
        // Left segment: at 0, source 10_000..12_000 -> mapping_offset = +10_000.
        // Right split segment: at 2_000, source 12_000..15_000 -> mapping_offset = +10_000.
        let right_target = TrackTarget {
            source_end_ms: 60_000,
            mapping_offset: 10_000,
            source_ms: 12_006,
            zoom: 1.0,
            gain: 1.0,
        };
        let prev_sync = TrackSyncState {
            was_playing: true,
            prev_timeline_ms: Some(1_990),
            prev_mapping_offset: Some(10_000),
            pending_seek: None,
            last_seek_at: None,
            last_paused_seek_ms: None,
        };

        let action = decide_playing_action(
            now,
            2_006,
            &right_target,
            12_010,
            Some(60_000),
            &PlayerState::Playing,
            true,
            false,
            prev_sync,
        );
        assert_eq!(action.seek, PlaySeekDecision::None);
        assert!(!action.start_playing);
    }

    #[test]
    fn non_contiguous_cut_and_timeline_jump_trigger_immediate_seek() {
        let now = Instant::now();
        let prev_sync = TrackSyncState {
            was_playing: true,
            prev_timeline_ms: Some(1_990),
            prev_mapping_offset: Some(10_000),
            pending_seek: None,
            last_seek_at: Some(now),
            last_paused_seek_ms: None,
        };

        // Even a small 40 ms ripple cut changes mapping_offset (10_000 -> 10_040).
        let cut_target = TrackTarget {
            source_end_ms: 60_000,
            mapping_offset: 10_040,
            source_ms: 12_046,
            zoom: 1.0,
            gain: 1.0,
        };
        let cut_action = decide_playing_action(
            now,
            2_006,
            &cut_target,
            12_006,
            Some(60_000),
            &PlayerState::Playing,
            true,
            false,
            prev_sync,
        );
        assert_eq!(cut_action.seek, PlaySeekDecision::Seek(12_046));

        // Backward timeline jump (same mapping offset) triggers seek immediately.
        let jump_target = TrackTarget {
            source_end_ms: 60_000,
            mapping_offset: 10_000,
            source_ms: 10_500,
            zoom: 1.0,
            gain: 1.0,
        };
        let jump_action = decide_playing_action(
            now,
            500,
            &jump_target,
            11_990,
            Some(60_000),
            &PlayerState::Playing,
            true,
            false,
            prev_sync,
        );
        assert_eq!(jump_action.seek, PlaySeekDecision::Seek(10_500));
    }

    #[test]
    fn drift_correction_respects_tolerance_and_cooldown() {
        let t0 = Instant::now();
        let target = TrackTarget {
            source_end_ms: 60_000,
            mapping_offset: 10_000,
            source_ms: 15_000,
            zoom: 1.0,
            gain: 1.0,
        };
        let sync = TrackSyncState {
            was_playing: true,
            prev_timeline_ms: Some(4_984),
            prev_mapping_offset: Some(10_000),
            pending_seek: None,
            last_seek_at: Some(t0),
            last_paused_seek_ms: None,
        };

        // Within drift tolerance -> no seek.
        let ok = decide_playing_action(
            t0 + Duration::from_secs(1),
            5_000,
            &target,
            15_100,
            Some(60_000),
            &PlayerState::Playing,
            true,
            false,
            sync,
        );
        assert_eq!(ok.seek, PlaySeekDecision::None);

        // Above drift tolerance, but cooldown not elapsed -> wait.
        let waiting = decide_playing_action(
            t0 + Duration::from_millis(50),
            5_000,
            &target,
            15_300,
            Some(60_000),
            &PlayerState::Playing,
            true,
            false,
            sync,
        );
        assert_eq!(waiting.seek, PlaySeekDecision::None);

        // Above drift tolerance after cooldown -> corrective seek.
        let corrected = decide_playing_action(
            t0 + Duration::from_millis(300),
            5_000,
            &target,
            15_300,
            Some(60_000),
            &PlayerState::Playing,
            true,
            false,
            sync,
        );
        assert_eq!(corrected.seek, PlaySeekDecision::Seek(15_000));

        let late = TrackSyncState {
            pending_seek: Some(PendingSeek {
                target_ms: 14_700,
                issued_at: t0,
            }),
            ..sync
        };
        let correction = |end| {
            decide_playing_action(
                t0 + Duration::from_millis(300),
                5_000,
                &TrackTarget {
                    source_end_ms: end,
                    ..target.clone()
                },
                14_700,
                Some(60_000),
                &PlayerState::Playing,
                true,
                false,
                late,
            )
            .seek
        };
        assert_eq!(correction(60_000), PlaySeekDecision::Seek(15_300));
        assert_eq!(correction(15_100), PlaySeekDecision::Seek(15_099));
    }

    #[test]
    fn paused_scrubbing_coalesces_in_flight_seeks_and_snaps_on_pause() {
        let t0 = Instant::now();

        // Transitioning from playing -> paused snaps when off by > PAUSE_SNAP_TOLERANCE_MS.
        let from_play = TrackSyncState {
            was_playing: true,
            prev_timeline_ms: Some(1_000),
            prev_mapping_offset: Some(5_000),
            ..Default::default()
        };
        let snap = decide_paused_action(t0, 6_000, 6_045, Some(60_000), true, false, from_play);
        assert!(snap.pause);
        assert_eq!(snap.seek, Some(6_000));

        // While paused and seeking within coalesce window, hold off duplicate seeks.
        let scrubbing = TrackSyncState {
            was_playing: false,
            last_paused_seek_ms: Some(6_000),
            last_seek_at: Some(t0),
            ..Default::default()
        };
        let held = decide_paused_action(
            t0 + Duration::from_millis(30),
            6_200,
            6_000,
            Some(60_000),
            false,
            true,
            scrubbing,
        );
        assert_eq!(held.seek, None);

        // Once the in-flight seek finishes, immediately seek to the latest scrub position.
        let landed = decide_paused_action(
            t0 + Duration::from_millis(40),
            6_200,
            6_000,
            Some(60_000),
            false,
            false,
            scrubbing,
        );
        assert_eq!(landed.seek, Some(6_200));

        // Same paused position does not re-seek.
        let settled = decide_paused_action(
            t0 + Duration::from_millis(80),
            6_000,
            6_000,
            Some(60_000),
            false,
            false,
            scrubbing,
        );
        assert_eq!(settled.seek, None);
    }

    #[test]
    fn clear_and_generation_change_release_track_players() {
        let sequence = Sequence {
            segments: vec![
                make_segment("a", 0, 0, 1_000, 5_000),
                make_segment("b", 1, 0, 2_000, 6_000),
            ],
            levels: [1.0, 0.5, 1.0],
        };
        let mut player = EditPlayer::default();
        player.sync(&sequence, 500, true, Some("source-a.mp4"), 1, None);
        assert!(player.tracks[0].player.is_some());
        assert!(player.tracks[1].player.is_some());
        assert!(player.tracks[2].player.is_none());
        assert_eq!(player.visible_track, Some(1));

        // Same path with a new source generation replaces existing players cleanly.
        player.intrinsic_size = Some((1920, 1080));
        player.sync(&sequence, 500, false, Some("source-a.mp4"), 2, None);
        assert_eq!(player.intrinsic_size, None);
        // While paused, only the visible track (track 1) opens a player.
        assert!(player.tracks[0].player.is_none());
        assert!(player.tracks[1].player.is_some());

        player.clear();
        assert!(player.tracks.iter().all(|slot| slot.player.is_none()));
        assert_eq!(player.path, None);
        assert_eq!(player.source_generation, None);
        assert_eq!(player.visible_track, None);
    }

    #[test]
    fn view_renders_offline_error_gap_and_playing_multitrack_elements() {
        let sequence = Sequence {
            segments: vec![
                make_segment("a", 0, 0, 1_000, 5_000),
                make_segment("b", 2, 0, 2_000, 6_000),
            ],
            levels: [0.6, 1.0, 0.9],
        };

        // Missing / demo media renders offline state without allocating players.
        let mut offline = EditPlayer::default();
        offline.sync(&sequence, 500, false, None, 1, None);
        assert!(offline.tracks.iter().all(|slot| slot.player.is_none()));
        let mut rt = rune::Runtime::new(
            offline,
            |p, _| p.view(640.0, 360.0),
            (640.0, 360.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        assert!(rt.find("edit-program-viewer").is_some());
        assert!(rt.find("edit-no-media").is_some());

        // Playing with two active tracks mounts track 0 behind the black backdrop
        // and track 2 inside the clipped zoom frame.
        let mut active = EditPlayer::default();
        active.sync(&sequence, 500, true, Some("clip-source.mp4"), 1, None);
        let mut rt = rune::Runtime::new(
            active,
            |p, _| p.view(640.0, 360.0),
            (640.0, 360.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        assert!(rt.find("edit-track-audio-0").is_some());
        assert!(rt.find("edit-letterbox-bg").is_some());
        assert!(rt.find("edit-program-frame").is_some());
        assert!(rt.find("edit-program-video-2").is_some());

        // Playback error renders an actionable message instead of a blank frame.
        let mut errored = EditPlayer::default();
        errored.path = Some("missing.mp4".into());
        errored.error = Some("Video preview unavailable: missing.mp4 was not found.".into());
        let mut rt = rune::Runtime::new(
            errored,
            |p, _| p.view(640.0, 360.0),
            (640.0, 360.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        assert!(rt.find("edit-preview-error").is_some());
    }

    #[test]
    fn ended_player_recovers_before_media_end_and_stops_at_media_end() {
        let now = Instant::now();
        let sync = TrackSyncState {
            was_playing: true,
            prev_timeline_ms: Some(1_000),
            prev_mapping_offset: Some(10_000),
            pending_seek: None,
            last_seek_at: None,
            last_paused_seek_ms: None,
        };

        // Player reported Ended well before media duration -> seek and resume.
        let mid_target = TrackTarget {
            source_end_ms: 60_000,
            mapping_offset: 10_000,
            source_ms: 11_016,
            zoom: 1.0,
            gain: 1.0,
        };
        let recover = decide_playing_action(
            now,
            1_016,
            &mid_target,
            11_016,
            Some(60_000),
            &PlayerState::Ended,
            false,
            false,
            sync,
        );
        assert_eq!(recover.seek, PlaySeekDecision::Seek(11_016));
        assert!(recover.start_playing);

        // Player reported Ended right at media end -> do not restart-loop.
        let end_target = TrackTarget {
            source_end_ms: 60_000,
            mapping_offset: 10_000,
            source_ms: 59_980,
            zoom: 1.0,
            gain: 1.0,
        };
        let end_sync = TrackSyncState {
            prev_timeline_ms: Some(49_964),
            ..sync
        };
        let at_end = decide_playing_action(
            now,
            49_980,
            &end_target,
            60_000,
            Some(60_000),
            &PlayerState::Ended,
            false,
            false,
            end_sync,
        );
        assert_eq!(at_end.seek, PlaySeekDecision::None);
        assert!(!at_end.start_playing);
    }

    #[test]
    fn play_during_priming_cancels_prime_and_restores_audio_and_seek() {
        let now = Instant::now();
        let target = TrackTarget {
            source_end_ms: 60_000,
            mapping_offset: 10_000,
            source_ms: 12_345,
            zoom: 1.0,
            gain: 0.75,
        };
        let player = Player::file("unused-edit-prime.mp4");
        let mut slot = TrackSlot {
            player: Some(player.clone()),
            prime: PrimeState::Active {
                started_at: now,
                ready_at: None,
                target_ms: 10_000,
            },
            ..Default::default()
        };

        assert!(handle_track_priming(
            &mut slot, &player, &target, 2_345, true, now
        ));
        assert_eq!(slot.prime, PrimeState::Idle);
        assert!(slot.sync.was_playing);
        assert_eq!(slot.sync.pending_seek.map(|p| p.target_ms), Some(12_345));
        assert_eq!(slot.applied_muted, Some(false));
        assert!((slot.applied_volume.unwrap() - 0.75).abs() < 1e-6);
    }

    #[test]
    fn sanitize_handles_invalid_tracks_zero_durations_and_non_finite_values() {
        let mut bad_track = make_segment("bad", TRACKS + 1, 0, 0, 1_000);
        bad_track.zoom = 2.0;
        let zero_dur = make_segment("empty", 0, 0, 500, 500);
        let mut nan_seg = make_segment("nan", 1, 0, 0, 1_000);
        nan_seg.zoom = f32::NAN;
        nan_seg.volume = f32::INFINITY;

        let sequence = Sequence {
            segments: vec![bad_track, zero_dur, nan_seg],
            levels: [1.0, f32::NAN, 1.0],
        };
        let plan = evaluate_sequence(&sequence, 100);
        assert_eq!(plan.visible_track, Some(1));
        assert_eq!(plan.visible_zoom, MIN_ZOOM);
        assert_eq!(plan.tracks[1].as_ref().unwrap().gain, 0.0);

        // Zero and non-finite monitor dimensions produce empty rects safely.
        let degenerate = compute_zoom_layout(-10.0, f32::NAN, Some((1920, 1080)), 2.5);
        assert_eq!(degenerate.frame.w, 0.0);
        assert_eq!(degenerate.frame.h, 0.0);
    }
}
