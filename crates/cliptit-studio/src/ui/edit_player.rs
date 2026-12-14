//! Multitrack program preview player for the clip editor.
//!
//! Each linked audio/video lane owns an independent Rune video `Player` on the
//! shared source file. The highest active track supplies the zoomed picture
//! inside a black letterboxed frame, and all active tracks mix audio using
//! `track_level * segment_volume`. The editor core owns the master clock.

use super::*;
use cliptit_core::{MAX_ZOOM, MIN_ZOOM, Parameter, Segment, Sequence, TRACKS};
use rune::{Align, SurfaceFit};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Maximum time after `AVPlayer` reaches ready state to wait for the first decoded frame.
const PRIME_FRAME_WAIT: Duration = Duration::from_millis(300);
/// Hard cap on paused startup priming when a headless or stalled runtime stays `Loading`.
const PRIME_LOAD_TIMEOUT: Duration = Duration::from_secs(5);
/// Base forward timeline delta above expected playback advance that counts as a jump.
const TIMELINE_JUMP_MS: u64 = 250;
/// Base allowed decoder drift from the editor master clock at 1x before correcting.
/// Scales linearly with forward shuttle rates above 1x so wall-clock tolerance stays consistent.
const DRIFT_TOLERANCE_MS: u64 = 150;
/// Base allowed offset when resuming playback from pause without forcing a fresh seek.
const RESUME_TOLERANCE_MS: u64 = 60;
/// Allowed offset when pausing playback before snapping the frozen frame to the clock.
const PAUSE_SNAP_TOLERANCE_MS: u64 = 20;
/// Minimum interval before the first steady-state drift-correction seek.
const DRIFT_SEEK_COOLDOWN: Duration = Duration::from_millis(250);
/// Time moderate drift (between 1x and 2x tolerance) must persist before triggering a seek.
const DRIFT_CONFIRM_DURATION: Duration = Duration::from_millis(120);
/// Grace window after a forward rate change while CoreMedia settles at the new rate.
const RATE_CHANGE_GRACE: Duration = Duration::from_millis(300);
/// Clean in-sync playback duration required to reset exponential drift-seek backoff.
const DRIFT_BACKOFF_RESET: Duration = Duration::from_millis(1_500);
/// Time after which an unsettled seek can be retried during playback.
/// Kept close to Rune's 2 s settle timeout so slow long-GOP exact seeks finish instead of looping.
const SEEK_STUCK_TIMEOUT: Duration = Duration::from_millis(1_500);
/// Max wait while paused scrubbing before superseding an in-flight seek.
const PAUSED_SCRUB_COALESCE: Duration = Duration::from_millis(350);
/// Wall-clock lookahead window for warming upcoming tracks and pre-rolling cuts.
const PREROLL_LEAD_WALL_MS: f64 = 1_200.0;
/// Base cap on post-seek lead compensation at 1x (scales with forward shuttle rate).
const MAX_LEAD_COMPENSATION_MS: u64 = 600;
/// Minimum positive playback rate forwarded to Rune's native player.
const MIN_NATIVE_RATE: f64 = 0.01;
/// Maximum playback rate magnitude supported by Rune's native player.
const MAX_NATIVE_RATE: f64 = 64.0;
/// Minimum rate delta required before pushing a rate update to the native player.
const RATE_EPSILON: f32 = 1e-4;
/// Gains at or below this threshold mute the track player.
const MUTE_EPSILON: f32 = 1e-4;
/// Minimum gain delta required before pushing a volume update to the native player.
const VOLUME_EPSILON: f32 = 0.002;
/// Margin at the end of the source media where `PlayerState::Ended` is expected.
const END_EPSILON_MS: u64 = 50;
/// Maximum simultaneously active, pre-rolling, and standby video players.
const MAX_CONCURRENT_PLAYERS: usize = TRACKS + 1;
/// Default normalized framing center (centered crop).
const DEFAULT_CENTER: [f32; 2] = [0.5; 2];

const ERROR_COLOR: &str = "#f09b95";

const TRACK_AUDIO_KEYS: [&str; TRACKS] = [
    "edit-track-audio-0",
    "edit-track-audio-1",
    "edit-track-audio-2",
];
const TRACK_VIDEO_KEYS: [&str; TRACKS] = [
    "edit-program-video-0",
    "edit-program-video-1",
    "edit-program-video-2",
];
const STANDBY_KEY: &str = "edit-track-standby";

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
    timeline_end_ms: u64,
    source_end_ms: u64,
    /// `start_ms - at_ms`. Invariant across contiguous split boundaries;
    /// changes across non-contiguous cuts, moves, swaps, and edits.
    mapping_offset: i128,
    source_ms: u64,
    gain: f32,
    /// True when this segment is audible now or fades above `MUTE_EPSILON` within lookahead.
    audible_soon: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct UpcomingSegment {
    track: usize,
    at_ms: u64,
    source_start_ms: u64,
    source_end_ms: u64,
    mapping_offset: i128,
    potentially_audible: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct FramePlan {
    tracks: [Option<TrackTarget>; TRACKS],
    /// Soonest upcoming segment per track for inactive track warmup.
    upcoming_entry: [Option<UpcomingSegment>; TRACKS],
    /// Soonest upcoming non-contiguous cut per active track for standby A/B pre-roll.
    upcoming_cut: [Option<UpcomingSegment>; TRACKS],
    visible_track: Option<usize>,
    visible_zoom: f32,
    visible_center: [f32; 2],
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
    is_drift_seek: bool,
    reset_drift_backoff: bool,
    drift_since: Option<Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PauseAction {
    pause: bool,
    seek: Option<u64>,
    record_target: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReverseAction {
    pause: bool,
    seek: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TrackSyncState {
    was_playing: bool,
    was_reverse: bool,
    prev_timeline_ms: Option<u64>,
    prev_sync_at: Option<Instant>,
    prev_rate_milli: u32,
    prev_mapping_offset: Option<i128>,
    pending_seek: Option<PendingSeek>,
    last_seek_at: Option<Instant>,
    last_rate_change_at: Option<Instant>,
    last_paused_seek_ms: Option<u64>,
    reverse_shown_ms: Option<u64>,
    drift_since: Option<Instant>,
    consecutive_drift_seeks: u8,
}

impl Default for TrackSyncState {
    fn default() -> Self {
        Self {
            was_playing: false,
            was_reverse: false,
            prev_timeline_ms: None,
            prev_sync_at: None,
            prev_rate_milli: 1_000,
            prev_mapping_offset: None,
            pending_seek: None,
            last_seek_at: None,
            last_rate_change_at: None,
            last_paused_seek_ms: None,
            reverse_shown_ms: None,
            drift_since: None,
            consecutive_drift_seeks: 0,
        }
    }
}

struct TrackSlot {
    player: Option<Player>,
    waker_attached: bool,
    prime: PrimeState,
    sync: TrackSyncState,
    applied_muted: Option<bool>,
    applied_volume: Option<f32>,
    applied_rate: Option<f32>,
    active: bool,
    prerolling: bool,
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
            applied_rate: None,
            active: false,
            prerolling: false,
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
        self.applied_rate = None;
        self.active = false;
        self.prerolling = false;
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
                (prev == 0.0 && volume > 0.0)
                    || (volume == 0.0 && prev != 0.0)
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

    /// Push a positive playback rate to Rune only when it changed, avoiding redundant wake storms.
    fn apply_rate(&mut self, rate: f64) -> bool {
        let Some(player) = self.player.as_ref() else {
            return false;
        };
        let native_rate = rate.abs().clamp(MIN_NATIVE_RATE, MAX_NATIVE_RATE) as f32;
        let changed = self
            .applied_rate
            .is_none_or(|prev| (prev - native_rate).abs() >= RATE_EPSILON);
        if changed {
            player.set_rate(native_rate);
            self.applied_rate = Some(native_rate);
        }
        changed
    }

    fn set_inactive(&mut self) {
        self.active = false;
        self.prerolling = false;
        self.prime = PrimeState::Idle;
        self.sync.was_playing = false;
        self.sync.was_reverse = false;
        self.sync.prev_mapping_offset = None;
        self.sync.prev_timeline_ms = None;
        self.sync.prev_sync_at = None;
        self.sync.pending_seek = None;
        self.sync.reverse_shown_ms = None;
        self.sync.drift_since = None;
        self.sync.consecutive_drift_seeks = 0;
        if let Some(player) = self.player.as_ref()
            && player.is_playing()
        {
            player.pause();
        }
        self.apply_audio(0.0);
    }
}

#[derive(Default)]
struct StandbySlot {
    slot: TrackSlot,
    target: Option<UpcomingSegment>,
}

impl StandbySlot {
    fn release(&mut self) {
        self.slot.release();
        self.target = None;
    }

    fn park(&mut self) {
        self.target = None;
        self.slot.set_inactive();
    }
}

#[derive(PartialEq)]
pub(super) struct Presentation {
    track: Option<usize>,
    size: Option<(u32, u32)>,
    error: Option<String>,
    pub priming: bool,
    backing_error: Option<String>,
    // A/B cuts can replace the underlying player on the same visible track.
    mounted: [Option<usize>; TRACKS],
    standby: Option<usize>,
    zoom: f32,
    center: [f32; 2],
    vertical: bool,
    forward: bool,
}

pub(super) struct EditPlayer {
    center: [f32; 2],
    vertical: bool,
    source_generation: Option<u64>,
    path: Option<Arc<str>>,
    tracks: [TrackSlot; TRACKS],
    standby: StandbySlot,
    warming_since: Option<Instant>,
    warmup: Duration,
    visible_track: Option<usize>,
    visible_zoom: f32,
    playing: bool,
    rate: f64,
    intrinsic_size: Option<(u32, u32)>,
    error: Option<String>,
}

impl Default for EditPlayer {
    fn default() -> Self {
        Self {
            source_generation: None,
            path: None,
            tracks: std::array::from_fn(|_| TrackSlot::default()),
            standby: StandbySlot::default(),
            warming_since: None,
            warmup: Duration::ZERO,
            visible_track: None,
            visible_zoom: MIN_ZOOM,
            center: DEFAULT_CENTER,
            vertical: false,
            playing: false,
            rate: 1.0,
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

/// The program holds the final frame at Out when paused or starting in reverse.
pub(super) fn sample_ms(position: u64, duration: u64, playing: bool, rate: f64) -> u64 {
    if !playing || rate < 0. {
        position.min(duration.saturating_sub(1))
    } else {
        position
    }
}

impl EditPlayer {
    /// Set playback shuttle speed before calling [`sync`](Self::sync).
    ///
    /// Positive rates play natively through Rune (`+0.5, 1, 2, 4, 8`); negative
    /// rates drive muted coalesced seek playback on the visible track. Storing
    /// the rate here avoids touching native players until `sync` reconciles
    /// only actual changes.
    pub(super) fn set_rate(&mut self, rate: f64) {
        self.rate = sanitize_rate(rate);
    }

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
            self.warming_since = None;
            self.warmup = Duration::ZERO;
            self.path = normalized_path.map(Arc::<str>::from);
        }

        let rate = self.rate;
        if !playing || rate < 0. {
            self.warming_since = None;
        }
        let reverse = playing && rate < 0.0;
        let forward = playing && rate > 0.0;

        let duration_ms = sequence.duration_ms();
        let position_ms = sample_ms(position_ms, duration_ms, playing, rate);

        let lookahead_ms = if forward {
            (PREROLL_LEAD_WALL_MS * rate).round() as u64
        } else {
            0
        };
        let plan = evaluate_sequence_with_lookahead(sequence, position_ms, lookahead_ms);
        self.visible_track = plan.visible_track;
        self.visible_zoom = plan.visible_zoom;
        self.center = plan.visible_center;
        self.vertical = sequence.vertical;
        self.playing = playing;

        let Some(media_path) = self.path.clone() else {
            for slot in &mut self.tracks {
                slot.set_inactive();
            }
            self.standby.park();
            self.error = None;
            return;
        };

        let now = Instant::now();
        if !forward {
            self.standby.park();
        }

        // Decide per-track role first so silent covered tracks do not waste
        // hardware video decode while upcoming tracks stay within budget.
        let mut roles: [TrackRole; TRACKS] = [TrackRole::Inactive; TRACKS];
        let mut running_players = 0usize;
        for track in 0..TRACKS {
            let is_visible = plan.visible_track == Some(track);
            if let Some(target) = plan.tracks[track].as_ref() {
                if !playing || reverse {
                    if is_visible {
                        roles[track] = TrackRole::Active;
                        running_players += 1;
                    }
                } else if is_visible
                    || target.audible_soon
                    || track_uncovered_soon(&plan, track, position_ms, lookahead_ms)
                {
                    roles[track] = TrackRole::Active;
                    running_players += 1;
                }
            }
        }
        if forward {
            for track in (0..TRACKS).rev() {
                if roles[track] != TrackRole::Inactive || running_players >= MAX_CONCURRENT_PLAYERS
                {
                    continue;
                }
                if let Some(up) = plan.upcoming_entry[track]
                    && upcoming_needs_preroll(&plan, &up)
                    && let Some(preroll_src) =
                        preroll_source_ms(up.at_ms, up.source_start_ms, position_ms)
                {
                    roles[track] = TrackRole::Preroll(up, preroll_src);
                    running_players += 1;
                }
            }
        }

        // Perform instant A/B swap when a pre-rolled standby player matches a
        // newly entered cut or gap-bridging preroll on a track.
        if forward {
            for track in 0..TRACKS {
                let desired = match roles[track] {
                    TrackRole::Active => plan.tracks[track]
                        .as_ref()
                        .map(|t| (t.mapping_offset, false)),
                    TrackRole::Preroll(up, _) => Some((up.mapping_offset, true)),
                    TrackRole::Inactive => None,
                };
                if let Some((mapping_offset, is_preroll)) = desired
                    && self.tracks[track].sync.prev_mapping_offset != Some(mapping_offset)
                    && self.standby_matches_swap(
                        track,
                        mapping_offset,
                        position_ms,
                        rate,
                        is_preroll,
                        now,
                    )
                {
                    // A fresh seek can take longer than resuming the current
                    // picture. Learn the residual delay for the next cut.
                    let incoming = &self.standby.slot;
                    if !is_preroll
                        && rate == 1.
                        && !self.warmup.is_zero()
                        && incoming.sync.consecutive_drift_seeks == 0
                        && let Some(player) = &incoming.player
                        && !player.is_seeking()
                        && player.is_playing()
                    {
                        let expected = (i128::from(position_ms) + mapping_offset).max(0) as u64;
                        self.warmup =
                            adjust_warmup(self.warmup, expected, seconds_to_ms(player.time()));
                    }
                    std::mem::swap(&mut self.tracks[track], &mut self.standby.slot);
                    self.standby.target = None;
                    self.standby.slot.active = false;
                    self.standby.slot.prerolling = false;
                    self.standby.slot.apply_audio(0.0);
                    self.standby.slot.sync = TrackSyncState::default();
                }
            }
        }

        for track in 0..TRACKS {
            match roles[track] {
                TrackRole::Inactive => {
                    self.tracks[track].set_inactive();
                }
                TrackRole::Active => {
                    let Some(target) = plan.tracks[track].as_ref() else {
                        self.tracks[track].set_inactive();
                        continue;
                    };
                    let slot = &mut self.tracks[track];
                    slot.active = true;
                    slot.prerolling = false;
                    sync_track_slot(
                        slot,
                        &mut self.intrinsic_size,
                        &media_path,
                        target,
                        position_ms,
                        playing,
                        rate,
                        waker,
                        now,
                    );
                }
                TrackRole::Preroll(up, preroll_src) => {
                    let preroll_src = prepare_preroll(
                        &mut self.tracks[track],
                        up,
                        preroll_src,
                        self.warmup,
                        rate,
                        now,
                    );
                    let target = TrackTarget {
                        timeline_end_ms: up
                            .at_ms
                            .saturating_add(up.source_end_ms.saturating_sub(up.source_start_ms)),
                        source_end_ms: up.source_end_ms,
                        mapping_offset: up.mapping_offset,
                        source_ms: preroll_src,
                        gain: 0.0,
                        audible_soon: false,
                    };
                    let slot = &mut self.tracks[track];
                    slot.active = false;
                    slot.prerolling = true;
                    sync_track_slot(
                        slot,
                        &mut self.intrinsic_size,
                        &media_path,
                        &target,
                        position_ms,
                        true,
                        rate,
                        waker,
                        now,
                    );
                }
            }
        }

        if forward {
            self.sync_standby(
                &plan,
                &roles,
                running_players,
                position_ms,
                rate,
                &media_path,
                waker,
                now,
            );
        }

        self.error = self
            .visible_track
            .and_then(|track| self.tracks[track].error.clone());
    }

    fn standby_matches_swap(
        &self,
        track: usize,
        mapping_offset: i128,
        position_ms: u64,
        rate: f64,
        is_preroll: bool,
        now: Instant,
    ) -> bool {
        let Some(target) = self.standby.target else {
            return false;
        };
        if target.track != track || target.mapping_offset != mapping_offset {
            return false;
        }
        if !is_preroll {
            if position_ms < target.at_ms {
                return false;
            }
            let prev_rate = f64::from(self.standby.slot.sync.prev_rate_milli.max(10)) / 1_000.0;
            let effective_rate = rate.max(prev_rate);
            let expected_advance = self.standby.slot.sync.prev_sync_at.map_or(0, |prev_at| {
                let dt = now.saturating_duration_since(prev_at).as_secs_f64();
                (dt * effective_rate * 1_000.0).round() as u64
            });
            let max_delta = expected_advance.saturating_add(timeline_jump_slack_ms(effective_rate));
            let past_target = position_ms.saturating_sub(target.at_ms);
            if past_target > max_delta {
                return false;
            }
        }
        if self.standby.slot.error.is_some() {
            return false;
        }
        let Some(player) = self.standby.slot.player.as_ref() else {
            return false;
        };
        !matches!(player.state(), PlayerState::Failed(_))
    }

    #[allow(clippy::too_many_arguments)]
    fn sync_standby(
        &mut self,
        plan: &FramePlan,
        roles: &[TrackRole; TRACKS],
        running_players: usize,
        position_ms: u64,
        rate: f64,
        media_path: &str,
        waker: Option<&Waker>,
        now: Instant,
    ) {
        if running_players >= MAX_CONCURRENT_PLAYERS {
            self.standby.park();
            return;
        }

        let mut best: Option<(UpcomingSegment, u64)> = None;
        for track in 0..TRACKS {
            if roles[track] != TrackRole::Active {
                continue;
            }
            let Some(up) = plan.upcoming_cut[track] else {
                continue;
            };
            if !upcoming_needs_preroll(plan, &up) {
                continue;
            }
            let Some(preroll_src) = preroll_source_ms(up.at_ms, up.source_start_ms, position_ms)
            else {
                continue;
            };
            let take = match best {
                None => true,
                Some((prev, _)) => {
                    up.at_ms < prev.at_ms || (up.at_ms == prev.at_ms && up.track > prev.track)
                }
            };
            if take {
                best = Some((up, preroll_src));
            }
        }

        let Some((cand, preroll_src)) = best else {
            self.standby.park();
            return;
        };

        let target_changed = self.standby.target.is_none_or(|prev| {
            prev.track != cand.track || prev.mapping_offset != cand.mapping_offset
        });
        if target_changed {
            self.standby.target = Some(cand);
            // Force a clean seek on a recycled standby player for the new cut.
            self.standby.slot.sync.prev_mapping_offset = None;
            self.standby.slot.sync.pending_seek = None;
            self.standby.slot.sync.drift_since = None;
            self.standby.slot.sync.consecutive_drift_seeks = 0;
        }

        let preroll_src = prepare_preroll(
            &mut self.standby.slot,
            cand,
            preroll_src,
            self.warmup,
            rate,
            now,
        );
        let target = TrackTarget {
            timeline_end_ms: cand
                .at_ms
                .saturating_add(cand.source_end_ms.saturating_sub(cand.source_start_ms)),
            source_end_ms: cand.source_end_ms,
            mapping_offset: cand.mapping_offset,
            source_ms: preroll_src,
            gain: 0.0,
            audible_soon: false,
        };
        self.standby.slot.active = false;
        self.standby.slot.prerolling = true;
        sync_track_slot(
            &mut self.standby.slot,
            &mut self.intrinsic_size,
            media_path,
            &target,
            position_ms,
            true,
            rate,
            waker,
            now,
        );
        if self.standby.slot.error.is_some() {
            self.standby.release();
        }
    }

    /// Wait only for initial forward motion. During a gap there is no decoder
    /// to wait for. The core also enforces a timeout if a decoder stalls.
    pub(super) fn ready_to_start(&mut self, position_ms: u64) -> bool {
        let Some(track) = self.visible_track else {
            return true;
        };
        let slot = &self.tracks[track];
        let Some(player) = slot.player.as_ref() else {
            return true;
        };
        if slot.error.is_some() {
            return true;
        }
        let Some(mapping) = slot.sync.prev_mapping_offset else {
            return false;
        };
        let start = (i128::from(position_ms) + mapping).max(0) as u64;
        let advance = seconds_to_ms(player.time()).saturating_sub(start);
        let started = self.warming_since.get_or_insert_with(Instant::now);
        if !player.is_seeking()
            && player.is_playing()
            && (5..=scaled_ms(150, self.rate)).contains(&advance)
        {
            self.warmup = started
                .elapsed()
                .min(Duration::from_millis(MAX_LEAD_COMPENSATION_MS));
            self.warming_since = None;
            return true;
        }
        false
    }

    fn backing_error(&self) -> Option<String> {
        self.tracks
            .iter()
            .enumerate()
            .filter(|(i, slot)| Some(*i) != self.visible_track && slot.active)
            .find_map(|(i, slot)| {
                slot.error
                    .as_ref()
                    .map(|message| format!("Track {} audio unavailable. {message}", i + 1))
            })
    }
    pub(super) fn presentation(&self) -> Presentation {
        Presentation {
            track: self.visible_track,
            backing_error: self.backing_error(),
            mounted: std::array::from_fn(|i| {
                let slot = &self.tracks[i];
                slot.player
                    .as_ref()
                    .filter(|_| slot.active || slot.prerolling)
                    .map(|p| p.surface().key())
            }),
            standby: self
                .standby
                .slot
                .player
                .as_ref()
                .filter(|_| self.standby.target.is_some())
                .map(|p| p.surface().key()),
            zoom: self.visible_zoom,
            center: self.center,
            vertical: self.vertical,
            forward: self.playing && self.rate > 0.,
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
        self.center = DEFAULT_CENTER;
        self.vertical = false;
        self.playing = false;
        self.rate = 1.0;
    }

    pub(super) fn picture_bounds(&self, width: f32, height: f32) -> [f32; 4] {
        let frame = framing(
            width,
            height,
            self.intrinsic_size,
            1.,
            self.vertical,
            self.center,
        )
        .frame;
        [frame.x, frame.y, frame.w, frame.h]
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

        // Mount non-visible active, pre-rolling, and standby forward tracks behind an
        // opaque black backdrop so Rune pulls their video surfaces, drives their audio,
        // and finishes hardware decode/preroll before cuts land.
        let mut mounted_backing = false;
        if self.playing && self.rate > 0.0 {
            let backing_w = width.min(1.0);
            let backing_h = height.min(1.0);
            for (track, slot) in self.tracks.iter().enumerate() {
                if Some(track) == self.visible_track
                    || (!slot.active && !slot.prerolling)
                    || slot.error.is_some()
                {
                    continue;
                }
                if let Some(player) = slot.player.as_ref() {
                    root = root.child(
                        el().key(TRACK_AUDIO_KEYS[track])
                            .w(backing_w)
                            .h(backing_h)
                            .absolute(0.0, 0.0)
                            .video(player, SurfaceFit::Fit),
                    );
                    mounted_backing = true;
                }
            }
            if self.standby.target.is_some()
                && self.standby.slot.error.is_none()
                && let Some(player) = self.standby.slot.player.as_ref()
            {
                root = root.child(
                    el().key(STANDBY_KEY)
                        .w(backing_w)
                        .h(backing_h)
                        .absolute(0.0, 0.0)
                        .video(player, SurfaceFit::Fit),
                );
                mounted_backing = true;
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
            let layout = framing(
                width,
                height,
                intrinsic,
                self.visible_zoom,
                self.vertical,
                self.center,
            );
            if layout.frame.w > 0.0 && layout.frame.h > 0.0 {
                let frame = el()
                    .key("edit-program-frame")
                    .w(layout.frame.w)
                    .h(layout.frame.h)
                    .absolute(layout.frame.x, layout.frame.y)
                    .fill(Color::BLACK)
                    .clip_soft(0.0)
                    .child(
                        el().key(TRACK_VIDEO_KEYS[track])
                            .w(layout.video.w)
                            .h(layout.video.h)
                            .absolute(layout.video.x, layout.video.y)
                            .video(player, SurfaceFit::Fit),
                    );
                root = root.child(frame);
            }
        }

        if let Some(warning) = self.backing_error() {
            root = root.child(
                label(&warning, 11., AMBER)
                    .key("edit-audio-warning")
                    .help(warning.clone())
                    .truncate()
                    .w((width - 20.).max(1.))
                    .fill(c(PANEL))
                    .px(8.)
                    .h(26.)
                    .absolute(10., 10.),
            );
        }
        root
    }

    fn release_players(&mut self) {
        for slot in &mut self.tracks {
            slot.release();
        }
        self.standby.release();
        self.intrinsic_size = None;
        self.error = None;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrackRole {
    Inactive,
    Active,
    Preroll(UpcomingSegment, u64),
}

#[allow(clippy::too_many_arguments)]
fn sync_track_slot(
    slot: &mut TrackSlot,
    intrinsic_size: &mut Option<(u32, u32)>,
    media_path: &str,
    target: &TrackTarget,
    position_ms: u64,
    playing: bool,
    rate: f64,
    waker: Option<&Waker>,
    now: Instant,
) {
    let just_opened = slot.player.is_none();
    if just_opened {
        open_track_player(
            slot,
            media_path,
            target,
            position_ms,
            playing,
            rate,
            waker,
            now,
        );
    } else if !slot.waker_attached
        && let Some(wake) = waker
        && let Some(player) = slot.player.as_ref()
    {
        player.set_waker(wake.clone());
        slot.waker_attached = true;
    }

    let Some(player) = slot.player.clone() else {
        return;
    };

    if let Some(size) = player.natural_size().filter(|&(w, h)| w > 0 && h > 0) {
        *intrinsic_size = Some(size);
    }

    let state = player.state();
    if let PlayerState::Failed(raw_error) = state {
        slot.prime = PrimeState::Idle;
        slot.sync.was_playing = false;
        slot.sync.was_reverse = false;
        slot.sync.pending_seek = None;
        slot.sync.reverse_shown_ms = None;
        slot.sync.drift_since = None;
        slot.sync.consecutive_drift_seeks = 0;
        slot.apply_audio(0.0);
        if player.is_playing() {
            player.pause();
        }
        let message = player::format_preview_error(Some(media_path), &raw_error);
        if slot.error.as_deref() != Some(message.as_str()) {
            slot.error = Some(message);
        }
        return;
    }
    slot.error = None;

    if just_opened {
        return;
    }

    if handle_track_priming(slot, &player, target, position_ms, playing, rate, now) {
        return;
    }

    let player_ms = seconds_to_ms(player.time());
    let media_duration_ms = player
        .duration()
        .filter(|d| d.is_finite() && *d > 0.0)
        .map(seconds_to_ms);

    if playing && rate > 0.0 {
        let rate_changed = slot.apply_rate(rate);
        if rate_changed && slot.sync.was_playing {
            slot.sync.last_rate_change_at = Some(now);
            slot.sync.consecutive_drift_seeks = 0;
            slot.sync.drift_since = None;
        }
        let action = decide_playing_action(
            now,
            position_ms,
            rate,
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
        if action.reset_drift_backoff {
            slot.sync.consecutive_drift_seeks = 0;
        }
        slot.sync.drift_since = action.drift_since;
        if let PlaySeekDecision::Seek(target_ms) = action.seek {
            player.seek(ms_to_seconds(target_ms));
            slot.sync.pending_seek = Some(PendingSeek {
                target_ms,
                issued_at: now,
            });
            slot.sync.last_seek_at = Some(now);
            if action.is_drift_seek {
                slot.sync.consecutive_drift_seeks =
                    slot.sync.consecutive_drift_seeks.saturating_add(1);
                slot.sync.drift_since = None;
            }
        }
        slot.apply_audio(target.gain);
        if action.start_playing {
            player.play();
        }
        slot.sync.was_playing = true;
        slot.sync.was_reverse = false;
        slot.sync.reverse_shown_ms = None;
        slot.sync.prev_timeline_ms = Some(position_ms);
        slot.sync.prev_sync_at = Some(now);
        slot.sync.prev_rate_milli = rate_to_milli(rate);
        slot.sync.prev_mapping_offset = Some(target.mapping_offset);
        slot.sync.last_paused_seek_ms = None;
    } else if playing {
        // Reverse shuttle playback: muted, paused native player driven by
        // one coalesced exact seek at a time, matching source preview behavior.
        let action = decide_reverse_action(
            now,
            target.source_ms,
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
            slot.sync.reverse_shown_ms = Some(target_ms);
        }
        slot.sync.was_playing = false;
        slot.sync.was_reverse = true;
        slot.sync.prev_timeline_ms = Some(position_ms);
        slot.sync.prev_sync_at = Some(now);
        slot.sync.prev_mapping_offset = Some(target.mapping_offset);
        slot.sync.pending_seek = None;
        slot.sync.last_paused_seek_ms = None;
        slot.sync.drift_since = None;
        slot.sync.consecutive_drift_seeks = 0;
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
        slot.sync.was_reverse = false;
        slot.sync.reverse_shown_ms = None;
        slot.sync.prev_timeline_ms = Some(position_ms);
        slot.sync.prev_sync_at = Some(now);
        slot.sync.prev_mapping_offset = Some(target.mapping_offset);
        slot.sync.pending_seek = None;
        slot.sync.drift_since = None;
        slot.sync.consecutive_drift_seeks = 0;
    }
}

#[allow(clippy::too_many_arguments)]
fn open_track_player(
    slot: &mut TrackSlot,
    path: &str,
    target: &TrackTarget,
    position_ms: u64,
    playing: bool,
    rate: f64,
    waker: Option<&Waker>,
    now: Instant,
) {
    let player = Player::file(path);
    player.set_looping(false);
    if let Some(wake) = waker {
        player.set_waker(wake.clone());
        slot.waker_attached = true;
    } else {
        slot.waker_attached = false;
    }
    slot.applied_muted = None;
    slot.applied_volume = None;
    slot.applied_rate = None;
    slot.error = None;

    if playing && rate > 0.0 {
        slot.prime = PrimeState::Idle;
        slot.player = Some(player.clone());
        slot.apply_rate(rate);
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
        slot.sync.was_reverse = false;
        slot.sync.reverse_shown_ms = None;
        slot.sync.prev_timeline_ms = Some(position_ms);
        slot.sync.prev_sync_at = Some(now);
        slot.sync.prev_rate_milli = rate_to_milli(rate);
        slot.sync.prev_mapping_offset = Some(target.mapping_offset);
        slot.sync.last_paused_seek_ms = None;
        slot.sync.drift_since = None;
        slot.sync.consecutive_drift_seeks = 0;
    } else {
        // Start a muted live AVPlayer on paused or reverse open instead of
        // letting Rune take its zero-tolerance macOS poster path, which can
        // fail on VODs with a leading empty edit list.
        slot.player = Some(player.clone());
        slot.apply_rate(1.0);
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
    rate: f64,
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

    if playing && rate > 0.0 {
        // Priming ran muted; snap back to the requested source timestamp and
        // apply the active forward rate before handing control to playback.
        slot.apply_rate(rate);
        player.seek(ms_to_seconds(target.source_ms));
        slot.prime = PrimeState::Idle;
        slot.apply_audio(target.gain);
        if !player.is_playing() {
            player.play();
        }
        slot.sync.was_playing = true;
        slot.sync.was_reverse = false;
        slot.sync.reverse_shown_ms = None;
        slot.sync.prev_timeline_ms = Some(position_ms);
        slot.sync.prev_sync_at = Some(now);
        slot.sync.prev_rate_milli = rate_to_milli(rate);
        slot.sync.prev_mapping_offset = Some(target.mapping_offset);
        slot.sync.pending_seek = Some(PendingSeek {
            target_ms: target.source_ms,
            issued_at: now,
        });
        slot.sync.last_seek_at = Some(now);
        slot.sync.last_paused_seek_ms = None;
        slot.sync.drift_since = None;
        slot.sync.consecutive_drift_seeks = 0;
        return true;
    }

    let reverse = playing && rate < 0.0;
    let target_changed = !reverse && target_ms != target.source_ms;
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
            let snap_ms = if reverse { target.source_ms } else { target_ms };
            finish_track_priming_paused(
                slot,
                player,
                snap_ms,
                position_ms,
                target.mapping_offset,
                reverse,
                now,
            );
            return true;
        }
    } else if now.saturating_duration_since(started_at) >= PRIME_LOAD_TIMEOUT {
        let snap_ms = if reverse { target.source_ms } else { target_ms };
        finish_track_priming_paused(
            slot,
            player,
            snap_ms,
            position_ms,
            target.mapping_offset,
            reverse,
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
    reverse: bool,
    now: Instant,
) {
    slot.prime = PrimeState::Idle;
    slot.apply_audio(0.0);
    if player.is_playing() {
        player.pause();
    }
    player.seek(ms_to_seconds(target_ms));
    slot.sync.was_playing = false;
    slot.sync.was_reverse = reverse;
    slot.sync.prev_timeline_ms = Some(position_ms);
    slot.sync.prev_sync_at = Some(now);
    slot.sync.prev_mapping_offset = Some(mapping_offset);
    slot.sync.pending_seek = None;
    slot.sync.last_seek_at = Some(now);
    if reverse {
        slot.sync.reverse_shown_ms = Some(target_ms);
        slot.sync.last_paused_seek_ms = None;
    } else {
        slot.sync.reverse_shown_ms = None;
        slot.sync.last_paused_seek_ms = Some(target_ms);
    }
    slot.sync.drift_since = None;
    slot.sync.consecutive_drift_seeks = 0;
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

fn sanitize_center(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.5
    }
}

fn sanitize_gain(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn sanitize_rate(rate: f64) -> f64 {
    if !rate.is_finite() || rate == 0.0 {
        1.0
    } else {
        rate.signum() * rate.abs().clamp(MIN_NATIVE_RATE, MAX_NATIVE_RATE)
    }
}

fn rate_to_milli(rate: f64) -> u32 {
    (rate.abs().clamp(MIN_NATIVE_RATE, MAX_NATIVE_RATE) * 1_000.0).round() as u32
}

fn scaled_ms(base_ms: u64, rate: f64) -> u64 {
    (base_ms as f64 * rate.abs().max(1.0)).round() as u64
}

fn timeline_jump_slack_ms(rate: f64) -> u64 {
    let extra = ((rate.abs() - 1.0).max(0.0) * 25.0).round() as u64;
    TIMELINE_JUMP_MS.saturating_add(extra)
}

fn drift_cooldown(consecutive_drift_seeks: u8) -> Duration {
    match consecutive_drift_seeks {
        0 => DRIFT_SEEK_COOLDOWN,
        1 => Duration::from_millis(700),
        2 => Duration::from_millis(1_500),
        _ => Duration::from_millis(2_500),
    }
}

// Ignore stale samples or a player that has not caught up to its seek.
fn adjust_warmup(warmup: Duration, expected: u64, observed: u64) -> Duration {
    if expected.abs_diff(observed) > DRIFT_TOLERANCE_MS {
        return warmup;
    }
    let ms = (warmup.as_millis() as i128 + i128::from(expected) - i128::from(observed))
        .clamp(0, i128::from(MAX_LEAD_COMPENSATION_MS)) as u64;
    Duration::from_millis(ms)
}

// When a muted decoder starts mid-playback, the master clock keeps
// moving. Compensate only its first seek, using this file's measured startup
// latency. Never request a picture beyond the upcoming cut.
fn prepare_preroll(
    slot: &mut TrackSlot,
    up: UpcomingSegment,
    source_ms: u64,
    warmup: Duration,
    rate: f64,
    now: Instant,
) -> u64 {
    if slot.sync.prev_mapping_offset == Some(up.mapping_offset) || warmup.is_zero() {
        return source_ms;
    }
    slot.sync.last_rate_change_at = Some(now);
    let lead = (warmup.as_secs_f64() * rate * 1000.).round() as u64;
    source_ms.saturating_add(lead).min(up.source_start_ms)
}

fn preroll_source_ms(at_ms: u64, source_start_ms: u64, position_ms: u64) -> Option<u64> {
    let time_until = at_ms.checked_sub(position_ms)?;
    if time_until == 0 {
        return None;
    }
    source_start_ms.checked_sub(time_until)
}

fn segment_audible_within(segment: &Segment, offset_ms: u64, lookahead_ms: u64) -> bool {
    if segment.volume_keys.is_empty() {
        return false;
    }
    let window_end = offset_ms
        .saturating_add(lookahead_ms)
        .min(segment.duration_ms());
    if sanitize_gain(segment.value(Parameter::Volume, window_end)) > MUTE_EPSILON {
        return true;
    }
    segment.volume_keys.iter().any(|k| {
        k.offset_ms >= offset_ms
            && k.offset_ms <= window_end
            && sanitize_gain(k.value) > MUTE_EPSILON
    })
}

fn track_uncovered_soon(
    plan: &FramePlan,
    track: usize,
    position_ms: u64,
    lookahead_ms: u64,
) -> bool {
    let lookahead_end = position_ms.saturating_add(lookahead_ms);
    ((track + 1)..TRACKS).all(|upper| {
        plan.tracks[upper]
            .as_ref()
            .is_none_or(|target| target.timeline_end_ms <= lookahead_end)
    })
}

fn upcoming_needs_preroll(plan: &FramePlan, upcoming: &UpcomingSegment) -> bool {
    if upcoming.potentially_audible {
        return true;
    }
    ((upcoming.track + 1)..TRACKS).all(|upper| {
        plan.tracks[upper]
            .as_ref()
            .is_none_or(|target| target.timeline_end_ms <= upcoming.at_ms)
    })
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
/// lane index supplies the visible picture, zoom, and framing center; all active
/// lanes supply audio at `levels[track] * segment.value(Parameter::Volume, offset_ms)`.
#[cfg(test)]
fn evaluate_sequence(sequence: &Sequence, position_ms: u64) -> FramePlan {
    evaluate_sequence_with_lookahead(sequence, position_ms, 0)
}

/// Resolve active segments and lookahead transitions in a single zero-allocation pass.
fn evaluate_sequence_with_lookahead(
    sequence: &Sequence,
    position_ms: u64,
    lookahead_ms: u64,
) -> FramePlan {
    let mut tracks: [Option<TrackTarget>; TRACKS] = std::array::from_fn(|_| None);
    let mut active_segments: [Option<(&Segment, u64)>; TRACKS] = [None; TRACKS];
    let mut upcoming_first: [Option<UpcomingSegment>; TRACKS] = [None; TRACKS];
    let mut upcoming_alt: [Option<UpcomingSegment>; TRACKS] = [None; TRACKS];
    let lookahead_end = position_ms.saturating_add(lookahead_ms);

    for segment in &sequence.segments {
        if segment.track >= TRACKS {
            continue;
        }
        let duration = segment.duration_ms();
        if duration == 0 {
            continue;
        }
        let seg_end = segment.at_ms.saturating_add(duration);
        if position_ms >= segment.at_ms && position_ms < seg_end {
            // Validated sequences never overlap on one lane. If an unvalidated
            // sequence overlaps, deterministically pick the segment starting latest.
            if let Some((prev, _)) = active_segments[segment.track]
                && segment.at_ms < prev.at_ms
            {
                continue;
            }
            let offset_ms = position_ms - segment.at_ms;
            let source_ms = segment.start_ms.saturating_add(offset_ms);
            let track_level = sanitize_gain(sequence.levels[segment.track]);
            let gain = effective_gain(track_level, segment.value(Parameter::Volume, offset_ms));
            let audible_soon = gain > MUTE_EPSILON
                || (lookahead_ms > 0
                    && track_level > MUTE_EPSILON
                    && segment_audible_within(segment, offset_ms, lookahead_ms));
            active_segments[segment.track] = Some((segment, offset_ms));
            tracks[segment.track] = Some(TrackTarget {
                timeline_end_ms: seg_end,
                source_end_ms: segment.end_ms,
                mapping_offset: i128::from(segment.start_ms) - i128::from(segment.at_ms),
                source_ms,
                gain,
                audible_soon,
            });
        } else if lookahead_ms > 0 && segment.at_ms > position_ms && segment.at_ms <= lookahead_end
        {
            let track_level = sanitize_gain(sequence.levels[segment.track]);
            let potentially_audible = track_level > MUTE_EPSILON
                && (sanitize_gain(segment.volume) > MUTE_EPSILON
                    || segment
                        .volume_keys
                        .iter()
                        .any(|k| sanitize_gain(k.value) > MUTE_EPSILON));
            let cand = UpcomingSegment {
                track: segment.track,
                at_ms: segment.at_ms,
                source_start_ms: segment.start_ms,
                source_end_ms: segment.end_ms,
                mapping_offset: i128::from(segment.start_ms) - i128::from(segment.at_ms),
                potentially_audible,
            };
            match upcoming_first[segment.track] {
                None => {
                    upcoming_first[segment.track] = Some(cand);
                }
                Some(first) if cand.at_ms < first.at_ms => {
                    if first.mapping_offset != cand.mapping_offset
                        && upcoming_alt[segment.track].is_none_or(|alt| first.at_ms < alt.at_ms)
                    {
                        upcoming_alt[segment.track] = Some(first);
                    }
                    upcoming_first[segment.track] = Some(cand);
                }
                Some(first) if cand.mapping_offset != first.mapping_offset => {
                    if upcoming_alt[segment.track].is_none_or(|alt| cand.at_ms < alt.at_ms) {
                        upcoming_alt[segment.track] = Some(cand);
                    }
                }
                Some(_) => {}
            }
        }
    }

    let mut upcoming_cut: [Option<UpcomingSegment>; TRACKS] = [None; TRACKS];
    for track in 0..TRACKS {
        if let Some(active) = tracks[track].as_ref() {
            upcoming_cut[track] = match upcoming_first[track] {
                Some(first) if first.mapping_offset != active.mapping_offset => Some(first),
                Some(_) => upcoming_alt[track],
                None => None,
            };
        }
    }

    let visible_track = (0..TRACKS).rev().find(|&track| tracks[track].is_some());
    let (visible_zoom, visible_center) = visible_track
        .and_then(|track| active_segments[track])
        .map_or((MIN_ZOOM, DEFAULT_CENTER), |(segment, offset_ms)| {
            (
                sanitize_zoom(segment.value(Parameter::Zoom, offset_ms)),
                [
                    sanitize_center(segment.value(Parameter::CenterX, offset_ms)),
                    sanitize_center(segment.value(Parameter::CenterY, offset_ms)),
                ],
            )
        });

    FramePlan {
        tracks,
        upcoming_entry: upcoming_first,
        upcoming_cut,
        visible_track,
        visible_zoom,
        visible_center,
    }
}

/// Compute the aspect-preserving letterboxed frame and centered zoomed video
/// rectangle inside a `(view_w, view_h)` monitor.
#[cfg(test)]
fn compute_zoom_layout(w: f32, h: f32, size: Option<(u32, u32)>, z: f32) -> ZoomLayout {
    framing(w, h, size, z, false, DEFAULT_CENTER)
}
fn framing(
    view_w: f32,
    view_h: f32,
    intrinsic: Option<(u32, u32)>,
    zoom: f32,
    vertical: bool,
    center: [f32; 2],
) -> ZoomLayout {
    let view_w = sanitize_extent(view_w);
    let view_h = sanitize_extent(view_h);
    let zoom = sanitize_zoom(zoom);
    let center = [sanitize_center(center[0]), sanitize_center(center[1])];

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

    let intrinsic = intrinsic.filter(|&(w, h)| w > 0 && h > 0);
    let canvas = if vertical { Some((9, 16)) } else { intrinsic };
    let frame = match canvas {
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

    let (vw, vh) = if vertical && let Some((w, h)) = intrinsic {
        let scale = (frame.w / w as f32).max(frame.h / h as f32) * zoom;
        (scale * w as f32, scale * h as f32)
    } else {
        (frame.w * zoom, frame.h * zoom)
    };
    let video = Rect {
        x: (frame.w - vw) * center[0],
        y: (frame.h - vh) * center[1],
        w: vw,
        h: vh,
    };

    ZoomLayout { frame, video }
}

#[allow(clippy::too_many_arguments)]
fn decide_playing_action(
    now: Instant,
    position_ms: u64,
    rate: f64,
    target: &TrackTarget,
    player_ms: u64,
    media_duration_ms: Option<u64>,
    player_state: &PlayerState,
    is_playing: bool,
    is_seeking: bool,
    sync: TrackSyncState,
) -> PlayAction {
    let rate = rate.abs().clamp(MIN_NATIVE_RATE, MAX_NATIVE_RATE);
    let drift_tol = scaled_ms(DRIFT_TOLERANCE_MS, rate);
    let large_drift_tol = drift_tol.saturating_mul(2);
    let resume_tol = scaled_ms(RESUME_TOLERANCE_MS, rate);
    let cooldown = drift_cooldown(sync.consecutive_drift_seeks);

    let effective_target = clamp_to_media_duration(target.source_ms, media_duration_ms);
    let at_media_end = media_duration_ms
        .is_some_and(|duration| target.source_ms.saturating_add(END_EPSILON_MS) >= duration);
    let ended = matches!(player_state, PlayerState::Ended);
    let loading = matches!(player_state, PlayerState::Loading);

    let mut clear_pending = false;
    let mut pending = sync.pending_seek;
    if let Some(in_flight) = pending {
        let elapsed = now.saturating_duration_since(in_flight.issued_at);
        let close_enough = !is_seeking && player_ms.abs_diff(effective_target) <= drift_tol;
        let cooled_down = !is_seeking && elapsed >= cooldown;
        let stuck = elapsed >= SEEK_STUCK_TIMEOUT;
        if close_enough || cooled_down || stuck {
            pending = None;
            clear_pending = true;
        }
    }

    if !sync.was_playing {
        // Starting playback from pause, reverse, or entering a segment from a gap.
        let already_aligned = !is_seeking
            && !ended
            && !loading
            && pending.is_none()
            && player_ms.abs_diff(effective_target) <= resume_tol;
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
            is_drift_seek: false,
            reset_drift_backoff: true,
            drift_since: None,
        };
    }

    let prev_rate = f64::from(sync.prev_rate_milli.max(10)) / 1_000.0;
    let effective_rate = rate.max(prev_rate);
    let expected_advance = sync.prev_sync_at.map_or(0, |prev_at| {
        let dt = now.saturating_duration_since(prev_at).as_secs_f64();
        (dt * effective_rate * 1_000.0).round() as u64
    });
    let max_normal_delta = expected_advance.saturating_add(timeline_jump_slack_ms(effective_rate));
    let timeline_jumped = sync.prev_timeline_ms.is_none_or(|prev| {
        position_ms < prev || position_ms.saturating_sub(prev) > max_normal_delta
    });
    let mapping_changed = sync.prev_mapping_offset != Some(target.mapping_offset);

    if timeline_jumped || mapping_changed {
        return PlayAction {
            seek: PlaySeekDecision::Seek(target.source_ms),
            start_playing: !is_playing,
            clear_pending: true,
            is_drift_seek: false,
            reset_drift_backoff: true,
            drift_since: None,
        };
    }

    if ended {
        if !at_media_end {
            return PlayAction {
                seek: PlaySeekDecision::Seek(target.source_ms),
                start_playing: true,
                clear_pending: true,
                is_drift_seek: false,
                reset_drift_backoff: true,
                drift_since: None,
            };
        }
        return PlayAction {
            seek: PlaySeekDecision::None,
            start_playing: false,
            clear_pending,
            is_drift_seek: false,
            reset_drift_backoff: false,
            drift_since: None,
        };
    }

    let in_rate_grace = sync
        .last_rate_change_at
        .is_some_and(|at| now.saturating_duration_since(at) < RATE_CHANGE_GRACE);
    let cooldown_ok = sync
        .last_seek_at
        .is_none_or(|last| now.saturating_duration_since(last) >= cooldown);
    let drift = player_ms.abs_diff(effective_target);

    let next_drift_since =
        if pending.is_none() && !is_seeking && !loading && !in_rate_grace && drift > drift_tol {
            Some(sync.drift_since.unwrap_or(now))
        } else {
            None
        };

    let drift_confirmed = drift >= large_drift_tol
        || next_drift_since
            .is_some_and(|since| now.saturating_duration_since(since) >= DRIFT_CONFIRM_DURATION);
    let drifted = pending.is_none()
        && !is_seeking
        && !loading
        && !in_rate_grace
        && cooldown_ok
        && drift > drift_tol
        && drift_confirmed;
    let seek_stuck = is_seeking
        && sync.pending_seek.is_some_and(|in_flight| {
            now.saturating_duration_since(in_flight.issued_at) >= SEEK_STUCK_TIMEOUT
        });

    let reset_drift_backoff = sync.consecutive_drift_seeks > 0
        && pending.is_none()
        && !is_seeking
        && drift <= drift_tol
        && sync
            .last_seek_at
            .is_none_or(|last| now.saturating_duration_since(last) >= DRIFT_BACKOFF_RESET);

    // A long-GOP seek can finish hundreds of milliseconds behind the
    // moving clock. Use that measured lag once on the correction. Repeating
    // the old request at the current time would incur the same lag on every
    // seek. Never predict across a cut or advance a seek that is still pending.
    let max_lead = scaled_ms(MAX_LEAD_COMPENSATION_MS, rate);
    let seek = if drifted && player_ms < effective_target && sync.pending_seek.is_some() {
        let lead = drift.min(max_lead);
        PlaySeekDecision::Seek(
            target
                .source_ms
                .saturating_add(lead)
                .min(target.source_end_ms.saturating_sub(1)),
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
        is_drift_seek: drifted && !seek_stuck,
        reset_drift_backoff,
        drift_since: if matches!(seek, PlaySeekDecision::Seek(_)) {
            None
        } else {
            next_drift_since
        },
    }
}

fn decide_reverse_action(
    now: Instant,
    target_source_ms: u64,
    is_playing: bool,
    is_seeking: bool,
    sync: TrackSyncState,
) -> ReverseAction {
    let seek_stuck = is_seeking
        && sync
            .last_seek_at
            .is_some_and(|last| now.saturating_duration_since(last) >= SEEK_STUCK_TIMEOUT);
    let ready_for_next = !is_seeking || seek_stuck;
    let should_seek = ready_for_next && sync.reverse_shown_ms != Some(target_source_ms);
    ReverseAction {
        pause: is_playing,
        seek: should_seek.then_some(target_source_ms),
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

    if sync.was_reverse {
        let needs_snap = sync.reverse_shown_ms != Some(target_source_ms)
            || player_ms.abs_diff(effective_target) > PAUSE_SNAP_TOLERANCE_MS;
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
            center_x: 0.5,
            center_y: 0.5,
            center_x_keys: vec![],
            center_y_keys: vec![],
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
            vertical: false,
            subtitles: Default::default(),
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
            vertical: false,
            subtitles: Default::default(),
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

    fn make_target(source_end_ms: u64, mapping_offset: i128, source_ms: u64) -> TrackTarget {
        TrackTarget {
            timeline_end_ms: source_end_ms.saturating_sub(mapping_offset.max(0) as u64),
            source_end_ms,
            mapping_offset,
            source_ms,
            gain: 1.0,
            audible_soon: true,
        }
    }

    #[test]
    fn contiguous_split_boundary_does_not_seek_while_playing() {
        let now = Instant::now();
        // Left segment: at 0, source 10_000..12_000 -> mapping_offset = +10_000.
        // Right split segment: at 2_000, source 12_000..15_000 -> mapping_offset = +10_000.
        let right_target = make_target(60_000, 10_000, 12_006);
        let prev_sync = TrackSyncState {
            was_playing: true,
            prev_timeline_ms: Some(1_990),
            prev_mapping_offset: Some(10_000),
            ..Default::default()
        };

        let action = decide_playing_action(
            now,
            2_006,
            1.0,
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
            last_seek_at: Some(now),
            ..Default::default()
        };

        // Even a small 40 ms ripple cut changes mapping_offset (10_000 -> 10_040).
        let cut_target = make_target(60_000, 10_040, 12_046);
        let cut_action = decide_playing_action(
            now,
            2_006,
            1.0,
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
        let jump_target = make_target(60_000, 10_000, 10_500);
        let jump_action = decide_playing_action(
            now,
            500,
            1.0,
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
        let target = make_target(60_000, 10_000, 15_000);
        let sync = TrackSyncState {
            was_playing: true,
            prev_timeline_ms: Some(4_984),
            prev_mapping_offset: Some(10_000),
            last_seek_at: Some(t0),
            ..Default::default()
        };

        // Within drift tolerance -> no seek.
        let ok = decide_playing_action(
            t0 + Duration::from_secs(1),
            5_000,
            1.0,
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
            1.0,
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
            1.0,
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
                1.0,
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
            vertical: false,
            subtitles: Default::default(),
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
            vertical: false,
            subtitles: Default::default(),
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

        rt.state.tracks[0].error = Some("Audio decoder failed".into());
        rt.invalidate();
        rt.frame(0.);
        assert!(rt.find("edit-audio-warning").is_some());
        assert!(rt.find("edit-program-video-2").is_some());
        let slot = &mut rt.state.tracks[2];
        slot.apply_audio(0.);
        slot.apply_audio(0.001);
        assert_eq!(slot.player.as_ref().unwrap().volume(), 0.001);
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
            ..Default::default()
        };

        // Player reported Ended well before media duration -> seek and resume.
        let mid_target = make_target(60_000, 10_000, 11_016);
        let recover = decide_playing_action(
            now,
            1_016,
            1.0,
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
        let end_target = make_target(60_000, 10_000, 59_980);
        let end_sync = TrackSyncState {
            prev_timeline_ms: Some(49_964),
            ..sync
        };
        let at_end = decide_playing_action(
            now,
            49_980,
            1.0,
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
        let mut target = make_target(60_000, 10_000, 12_345);
        target.gain = 0.75;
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
            &mut slot, &player, &target, 2_345, true, 2.0, now
        ));
        assert_eq!(slot.prime, PrimeState::Idle);
        assert!(slot.sync.was_playing);
        assert_eq!(slot.sync.pending_seek.map(|p| p.target_ms), Some(12_345));
        assert_eq!(slot.applied_muted, Some(false));
        assert!((slot.applied_volume.unwrap() - 0.75).abs() < 1e-6);
        assert_eq!(slot.applied_rate, Some(2.0));
        assert_eq!(player.rate(), 2.0);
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
            vertical: false,
            subtitles: Default::default(),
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

    #[test]
    fn shuttle_forward_rates_reach_rune_without_sync_storms_or_false_jumps() {
        let sequence = Sequence {
            vertical: false,
            subtitles: Default::default(),
            segments: vec![make_segment("a", 0, 0, 10_000, 90_000)],
            levels: [1.0, 1.0, 1.0],
        };
        let mut monitor = EditPlayer::default();
        assert_eq!(monitor.rate, 1.0);

        // Sanitization protects against zero and non-finite inputs.
        monitor.set_rate(0.0);
        assert_eq!(monitor.rate, 1.0);
        monitor.set_rate(f64::NAN);
        assert_eq!(monitor.rate, 1.0);
        monitor.set_rate(f64::INFINITY);
        assert_eq!(monitor.rate, 1.0);

        // Repeated calls with the same rate update Rune once and hold steady.
        for rate in [0.5, 1.0, 2.0, 4.0, 8.0] {
            monitor.set_rate(rate);
            monitor.sync(&sequence, 1_000, true, Some("shuttle.mp4"), 1, None);
            let p = monitor.tracks[0].player.clone().unwrap();
            assert!((p.rate() - rate as f32).abs() < 1e-5);
            assert!((monitor.tracks[0].applied_rate.unwrap() - rate as f32).abs() < 1e-5);
            // Calling set_rate with the same rate before sync must be a no-op on applied_rate.
            monitor.set_rate(rate);
            assert!(!monitor.tracks[0].apply_rate(rate));
        }

        // At 8x, a 50 ms frame advances 400 ms on the timeline (> 250 ms base) without
        // triggering a false timeline jump, while a true 1_500 ms jump still seeks at once.
        let t0 = Instant::now();
        let sync = TrackSyncState {
            was_playing: true,
            prev_timeline_ms: Some(1_000),
            prev_sync_at: Some(t0),
            prev_rate_milli: 8_000,
            prev_mapping_offset: Some(10_000),
            ..Default::default()
        };
        let normal_8x = decide_playing_action(
            t0 + Duration::from_millis(50),
            1_400,
            8.0,
            &make_target(90_000, 10_000, 11_400),
            11_200,
            Some(90_000),
            &PlayerState::Playing,
            true,
            false,
            sync,
        );
        assert_eq!(normal_8x.seek, PlaySeekDecision::None);

        let true_jump_8x = decide_playing_action(
            t0 + Duration::from_millis(16),
            2_500,
            8.0,
            &make_target(90_000, 10_000, 12_500),
            11_128,
            Some(90_000),
            &PlayerState::Playing,
            true,
            false,
            sync,
        );
        assert_eq!(true_jump_8x.seek, PlaySeekDecision::Seek(12_500));
    }

    #[test]
    fn drift_confirmation_rate_grace_and_backoff_prevent_seek_loops() {
        let t0 = Instant::now();
        let target = make_target(60_000, 10_000, 15_000);
        let base_sync = TrackSyncState {
            was_playing: true,
            prev_timeline_ms: Some(4_984),
            prev_sync_at: Some(t0 + Duration::from_millis(284)),
            prev_mapping_offset: Some(10_000),
            last_seek_at: Some(t0),
            ..Default::default()
        };

        // Moderate drift (200 ms: between 1x and 2x tolerance) must persist across
        // DRIFT_CONFIRM_DURATION before seeking so 1-frame display-link jitter never loops.
        let first_tick = decide_playing_action(
            t0 + Duration::from_millis(300),
            5_000,
            1.0,
            &target,
            15_200,
            Some(60_000),
            &PlayerState::Playing,
            true,
            false,
            base_sync,
        );
        assert_eq!(first_tick.seek, PlaySeekDecision::None);
        assert!(first_tick.drift_since.is_some());

        let confirmed_sync = TrackSyncState {
            drift_since: first_tick.drift_since,
            ..base_sync
        };
        let confirmed = decide_playing_action(
            t0 + Duration::from_millis(450),
            5_000,
            1.0,
            &target,
            15_200,
            Some(60_000),
            &PlayerState::Playing,
            true,
            false,
            confirmed_sync,
        );
        assert_eq!(confirmed.seek, PlaySeekDecision::Seek(15_000));
        assert!(confirmed.is_drift_seek);

        // During the post-rate-change grace window, drift does not trigger a seek.
        let rate_grace = TrackSyncState {
            last_rate_change_at: Some(t0 + Duration::from_millis(250)),
            ..base_sync
        };
        let suppressed = decide_playing_action(
            t0 + Duration::from_millis(400),
            5_000,
            4.0,
            &target,
            16_500,
            Some(60_000),
            &PlayerState::Playing,
            true,
            false,
            rate_grace,
        );
        assert_eq!(suppressed.seek, PlaySeekDecision::None);

        // Consecutive drift seeks back off cooldown (700 ms for 2nd seek) and reset
        // once playback runs cleanly past DRIFT_BACKOFF_RESET.
        let backed_off = TrackSyncState {
            consecutive_drift_seeks: 1,
            ..base_sync
        };
        let still_cooling = decide_playing_action(
            t0 + Duration::from_millis(400),
            5_000,
            1.0,
            &target,
            15_400,
            Some(60_000),
            &PlayerState::Playing,
            true,
            false,
            backed_off,
        );
        assert_eq!(still_cooling.seek, PlaySeekDecision::None);

        let after_backoff = decide_playing_action(
            t0 + Duration::from_millis(750),
            5_000,
            1.0,
            &target,
            15_400,
            Some(60_000),
            &PlayerState::Playing,
            true,
            false,
            backed_off,
        );
        assert_eq!(after_backoff.seek, PlaySeekDecision::Seek(15_000));

        let clean = decide_playing_action(
            t0 + Duration::from_millis(1_600),
            5_000,
            1.0,
            &target,
            15_020,
            Some(60_000),
            &PlayerState::Playing,
            true,
            false,
            backed_off,
        );
        assert_eq!(clean.seek, PlaySeekDecision::None);
        assert!(clean.reset_drift_backoff);
    }

    #[test]
    fn reverse_shuttle_mutes_coalesces_seeks_parks_hidden_tracks_and_resumes_cleanly() {
        let sequence = Sequence {
            vertical: false,
            subtitles: Default::default(),
            segments: vec![
                make_segment("base", 0, 0, 10_000, 30_000),
                make_segment("overlay", 1, 0, 40_000, 60_000),
            ],
            levels: [0.8, 0.9, 1.0],
        };
        let mut monitor = EditPlayer::default();
        // Start forward so both tracks open and play.
        monitor.set_rate(1.0);
        monitor.sync(&sequence, 5_000, true, Some("rev.mp4"), 1, None);
        let lower = monitor.tracks[0].player.clone().unwrap();
        let upper = monitor.tracks[1].player.clone().unwrap();
        assert!(!lower.muted() && !upper.muted());
        assert!(lower.is_playing() && upper.is_playing());

        // Switch to reverse shuttle (-2x): visible track pauses, mutes, and seeks;
        // non-visible track parks and unmounts from view.
        monitor.set_rate(-2.0);
        monitor.sync(&sequence, 4_900, true, Some("rev.mp4"), 1, None);
        assert!(upper.muted());
        assert!(!upper.is_playing());
        assert!(monitor.tracks[1].sync.was_reverse);
        assert_eq!(monitor.tracks[1].sync.reverse_shown_ms, Some(44_900));
        assert!(lower.muted());
        assert!(!lower.is_playing());
        assert!(!monitor.tracks[0].active);

        // Coalesced reverse seek logic skips overlapping seeks while one is in flight.
        let t0 = Instant::now();
        let rev_sync = TrackSyncState {
            was_reverse: true,
            reverse_shown_ms: Some(44_900),
            last_seek_at: Some(t0),
            ..Default::default()
        };
        let held = decide_reverse_action(
            t0 + Duration::from_millis(30),
            44_700,
            false,
            true,
            rev_sync,
        );
        assert_eq!(held.seek, None);
        let next = decide_reverse_action(
            t0 + Duration::from_millis(50),
            44_700,
            false,
            false,
            rev_sync,
        );
        assert_eq!(next.seek, Some(44_700));
        let same = decide_reverse_action(
            t0 + Duration::from_millis(60),
            44_900,
            false,
            false,
            rev_sync,
        );
        assert_eq!(same.seek, None);

        // Reverse -> Pause snaps only when paused target differs from reverse_shown_ms.
        let pause_snap = decide_paused_action(
            t0 + Duration::from_millis(70),
            44_600,
            44_900,
            Some(90_000),
            false,
            false,
            rev_sync,
        );
        assert_eq!(pause_snap.seek, Some(44_600));
        let pause_exact = decide_paused_action(
            t0 + Duration::from_millis(70),
            44_900,
            44_900,
            Some(90_000),
            false,
            false,
            rev_sync,
        );
        assert_eq!(pause_exact.seek, None);

        // Reverse -> Forward (+4x) resumes playback, applies rate, and restores audio mix.
        monitor.set_rate(4.0);
        monitor.sync(&sequence, 4_800, true, Some("rev.mp4"), 1, None);
        assert!(upper.is_playing());
        assert!(!upper.muted());
        assert_eq!(upper.rate(), 4.0);
        assert!(lower.is_playing());
        assert!(!lower.muted());
        assert_eq!(lower.rate(), 4.0);
    }

    #[test]
    fn silent_covered_track_skips_decode_until_uncovered_or_audible() {
        let mut base = make_segment("base", 0, 0, 10_000, 20_000);
        base.volume = 0.0;
        let overlay = make_segment("overlay", 1, 0, 30_000, 35_000);
        let sequence = Sequence {
            vertical: false,
            subtitles: Default::default(),
            segments: vec![base, overlay],
            levels: [1.0, 1.0, 1.0],
        };

        let mut monitor = EditPlayer::default();
        // At 1_000 ms, overlay covers track 0 for 4_000 ms (> 1_200 ms lookahead) and
        // track 0 is silent -> track 0 does not open a redundant video decoder.
        monitor.sync(&sequence, 1_000, true, Some("silent-base.mp4"), 1, None);
        assert!(monitor.tracks[1].player.is_some());
        assert!(monitor.tracks[0].player.is_none());

        // At 4_000 ms (1_000 ms before overlay ends at 5_000 ms), track 0 wakes up
        // muted so it is already warm when overlay ends.
        monitor.sync(&sequence, 4_000, true, Some("silent-base.mp4"), 1, None);
        assert!(monitor.tracks[0].player.is_some());
        assert!(monitor.tracks[0].active);
        assert!(monitor.tracks[0].player.as_ref().unwrap().muted());
    }

    #[test]
    fn preroll_learns_latency_and_only_leads_the_first_muted_seek() {
        let delay = adjust_warmup(Duration::from_millis(300), 1000, 930);
        assert_eq!(delay, Duration::from_millis(370));
        assert_eq!(adjust_warmup(delay, 1000, 9000), delay);
        assert_eq!(adjust_warmup(delay, 1000, 1070), Duration::from_millis(300));
        let mut slot = TrackSlot::default();
        let up = UpcomingSegment {
            track: 0,
            at_ms: 2000,
            source_start_ms: 1000,
            source_end_ms: 2000,
            mapping_offset: -1000,
            potentially_audible: true,
        };
        let now = Instant::now();
        assert_eq!(prepare_preroll(&mut slot, up, 200, delay, 1., now), 570);
        assert_eq!(prepare_preroll(&mut slot, up, 800, delay, 1., now), 1000);
        slot.sync.prev_mapping_offset = Some(up.mapping_offset);
        assert_eq!(prepare_preroll(&mut slot, up, 800, delay, 1., now), 800);
    }

    #[test]
    fn upcoming_inactive_track_prerolls_muted_before_entry() {
        let sequence = Sequence {
            vertical: false,
            subtitles: Default::default(),
            segments: vec![
                make_segment("base", 0, 0, 10_000, 20_000),
                make_segment("broll", 1, 5_000, 30_000, 35_000),
            ],
            levels: [1.0, 0.8, 1.0],
        };

        let mut monitor = EditPlayer::default();
        // Far before track 1 starts (5_000 - 1_000 = 4_000 ms > 1_200 ms): track 1 stays closed.
        monitor.sync(&sequence, 1_000, true, Some("preroll-track.mp4"), 1, None);
        assert!(monitor.tracks[1].player.is_none());

        // Within lookahead (4_000 ms -> 1_000 ms before entry): track 1 opens muted at 29_000 ms.
        monitor.sync(&sequence, 4_000, true, Some("preroll-track.mp4"), 1, None);
        assert!(!monitor.tracks[1].active);
        assert!(monitor.tracks[1].prerolling);
        let broll_player = monitor.tracks[1].player.clone().unwrap();
        assert!(broll_player.muted());
        assert!(broll_player.is_playing());
        assert_eq!(seconds_to_ms(broll_player.time()), 29_000);
        assert_eq!(monitor.tracks[1].sync.prev_mapping_offset, Some(25_000));

        // At 5_000 ms entry: track 1 promotes to active/visible, keeps the same player,
        // and unmutes without a cold open or mapping-offset change.
        monitor.sync(&sequence, 5_000, true, Some("preroll-track.mp4"), 1, None);
        assert_eq!(monitor.visible_track, Some(1));
        assert!(monitor.tracks[1].active);
        assert!(!monitor.tracks[1].prerolling);
        assert!(!broll_player.muted());
        assert!((broll_player.volume() - 0.8).abs() < 1e-5);
    }

    #[test]
    fn standby_prerolls_non_contiguous_cut_swaps_without_seek_and_recycles() {
        // Segment A (0..3000, offset +10_000) -> contiguous split A2 (2000..3000, offset +10_000)
        // -> jump cut B (3000..4000, offset +42_000) -> jump cut C (4000..7000, offset +76_000).
        let sequence = Sequence {
            vertical: false,
            subtitles: Default::default(),
            segments: vec![
                make_segment("a1", 0, 0, 10_000, 12_000),
                make_segment("a2", 0, 2_000, 12_000, 13_000),
                make_segment("b", 0, 3_000, 45_000, 46_000),
                make_segment("c", 0, 4_000, 80_000, 83_000),
            ],
            levels: [0.9, 1.0, 1.0],
        };

        let mut monitor = EditPlayer::default();
        // At 1_900 ms: contiguous split a2 is ignored as a cut, so standby targets jump cut B
        // (1_100 ms away <= 1_200 ms) at source 45_000 - 1_100 = 43_900 ms.
        monitor.sync(&sequence, 1_900, true, Some("cuts.mp4"), 1, None);
        let player_a = monitor.tracks[0].player.clone().unwrap();
        let standby_target = monitor.standby.target.expect("standby should target cut B");
        assert_eq!(standby_target.at_ms, 3_000);
        assert_eq!(standby_target.mapping_offset, 42_000);
        let player_b = monitor.standby.slot.player.clone().unwrap();
        assert!(player_b.muted());
        assert!(player_b.is_playing());
        assert_eq!(seconds_to_ms(player_b.time()), 43_900);

        // Standby mounts behind the opaque letterbox backdrop in view().
        // Test view() on a separate monitor because headless Runtime::frame probes
        // the synthetic path on disk and transitions non-existent files to Failed.
        let mut view_monitor = EditPlayer::default();
        view_monitor.sync(&sequence, 1_900, true, Some("cuts.mp4"), 1, None);
        let mut rt = rune::Runtime::new(
            view_monitor,
            |p, _| p.view(640.0, 360.0),
            (640.0, 360.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        assert!(rt.find(STANDBY_KEY).is_some());
        assert!(rt.find("edit-letterbox-bg").is_some());
        assert!(rt.find("edit-program-video-0").is_some());

        // Step smoothly up to and across the cut at 3_000 ms: player_b swaps into
        // tracks[0] unmuted without issuing a fresh jump seek, and recycled player_a
        // immediately moves into standby to pre-roll cut C (1_000 ms away).
        monitor.sync(&sequence, 2_984, true, Some("cuts.mp4"), 1, None);
        let standby_seek_before_cut = monitor.standby.slot.sync.last_seek_at;
        monitor.sync(&sequence, 3_000, true, Some("cuts.mp4"), 1, None);
        assert!(!player_b.muted());
        assert!((player_b.volume() - 0.9).abs() < 1e-5);
        assert_eq!(monitor.tracks[0].sync.prev_mapping_offset, Some(42_000));
        assert_eq!(
            monitor.tracks[0].sync.last_seek_at, standby_seek_before_cut,
            "cut swap should not issue a fresh seek on the pre-rolled player"
        );
        assert!(player_a.muted());
        let next_standby = monitor
            .standby
            .target
            .expect("recycled standby should target cut C");
        assert_eq!(next_standby.at_ms, 4_000);
        assert_eq!(next_standby.mapping_offset, 76_000);
        // Outgoing player_a was recycled into standby instead of allocating a third Player
        // and immediately sought to Cut C's pre-roll source timestamp (80_000 - 1_000 = 79_000).
        assert!(
            monitor
                .standby
                .slot
                .player
                .as_ref()
                .is_some_and(|p| p.surface().key() == player_a.surface().key())
        );
        assert_eq!(seconds_to_ms(player_a.time()), 79_000);

        // Clearing releases both track players and standby cleanly and resets rate.
        monitor.set_rate(4.0);
        monitor.clear();
        assert!(monitor.standby.slot.player.is_none());
        assert!(monitor.standby.target.is_none());
        assert_eq!(monitor.rate, 1.0);
    }

    #[test]
    fn reverse_from_exclusive_end_keeps_last_frame_visible_and_primes_muted() {
        let sequence = Sequence {
            vertical: false,
            subtitles: Default::default(),
            segments: vec![make_segment("clip", 0, 0, 10_000, 15_000)],
            levels: [1.0, 1.0, 1.0],
        };
        let mut monitor = EditPlayer::default();
        monitor.set_rate(-4.0);
        // Opening reverse playback right at sequence.duration_ms() keeps track 0 visible
        // instead of flashing black and primes muted to avoid macOS poster failures.
        monitor.sync(&sequence, 5_000, true, Some("rev-end.mp4"), 1, None);
        assert_eq!(monitor.visible_track, Some(0));
        let p = monitor.tracks[0].player.clone().unwrap();
        assert!(p.muted());
        assert!(matches!(monitor.tracks[0].prime, PrimeState::Active { .. }));
    }

    #[test]
    fn standby_bridges_short_gap_into_track_preroll_and_entry() {
        let sequence = Sequence {
            vertical: false,
            subtitles: Default::default(),
            segments: vec![
                make_segment("a", 0, 0, 10_000, 13_000),
                make_segment("b", 0, 3_300, 45_000, 48_000),
            ],
            levels: [1.0, 1.0, 1.0],
        };

        let mut monitor = EditPlayer::default();
        // At 2_500 ms (800 ms before B): standby pre-rolls B at 44_200 ms.
        monitor.sync(&sequence, 2_500, true, Some("gap.mp4"), 1, None);
        let player_b = monitor.standby.slot.player.clone().unwrap();
        assert_eq!(seconds_to_ms(player_b.time()), 44_200);

        // At 3_000 ms (inside the 300 ms gap): standby swaps into tracks[0] as prerolling
        // while keeping visible_track = None (black gap) and muted.
        monitor.sync(&sequence, 3_000, true, Some("gap.mp4"), 1, None);
        assert_eq!(monitor.visible_track, None);
        assert!(!monitor.tracks[0].active);
        assert!(monitor.tracks[0].prerolling);
        assert!(player_b.muted());
        assert!(
            monitor.tracks[0]
                .player
                .as_ref()
                .is_some_and(|p| p.surface().key() == player_b.surface().key())
        );

        // At 3_300 ms (entering B): tracks[0] promotes to active/visible and unmutes.
        monitor.sync(&sequence, 3_284, true, Some("gap.mp4"), 1, None);
        monitor.sync(&sequence, 3_300, true, Some("gap.mp4"), 1, None);
        assert_eq!(monitor.visible_track, Some(0));
        assert!(monitor.tracks[0].active);
        assert!(!monitor.tracks[0].prerolling);
        assert!(!player_b.muted());
    }

    #[test]
    fn evaluate_sequence_carries_visible_center_across_tracks_keyframes_overlaps_and_gaps() {
        let mut base = make_segment("base", 0, 0, 0, 5_000);
        base.center_x = 0.25;
        base.center_y = 0.75;

        let mut overlay = make_segment("overlay", 1, 1_000, 10_000, 12_000);
        overlay.center_x_keys = vec![
            Keyframe {
                offset_ms: 0,
                value: 0.0,
            },
            Keyframe {
                offset_ms: 2_000,
                value: 1.0,
            },
        ];
        overlay.center_y_keys = vec![
            Keyframe {
                offset_ms: 0,
                value: 1.0,
            },
            Keyframe {
                offset_ms: 2_000,
                value: 0.0,
            },
        ];

        let sequence = Sequence {
            vertical: true,
            subtitles: Default::default(),
            segments: vec![base, overlay],
            levels: [1.0, 1.0, 1.0],
        };

        let at_base = evaluate_sequence(&sequence, 500);
        assert_eq!(at_base.visible_track, Some(0));
        assert_eq!(at_base.visible_center, [0.25, 0.75]);

        let at_overlay_quarter = evaluate_sequence(&sequence, 1_500);
        assert_eq!(at_overlay_quarter.visible_track, Some(1));
        assert!((at_overlay_quarter.visible_center[0] - 0.25).abs() < 1e-6);
        assert!((at_overlay_quarter.visible_center[1] - 0.75).abs() < 1e-6);

        let at_overlay_mid = evaluate_sequence(&sequence, 2_000);
        assert_eq!(at_overlay_mid.visible_track, Some(1));
        assert!((at_overlay_mid.visible_center[0] - 0.5).abs() < 1e-6);
        assert!((at_overlay_mid.visible_center[1] - 0.5).abs() < 1e-6);

        let after_overlay = evaluate_sequence(&sequence, 3_500);
        assert_eq!(after_overlay.visible_track, Some(0));
        assert_eq!(after_overlay.visible_center, [0.25, 0.75]);

        let in_gap = evaluate_sequence(&sequence, 6_000);
        assert_eq!(in_gap.visible_track, None);
        assert_eq!(in_gap.visible_center, DEFAULT_CENTER);

        // Unvalidated overlapping segments on one track must source zoom and center
        // from the same latest-starting winning segment.
        let mut earlier = make_segment("earlier", 0, 0, 0, 4_000);
        earlier.zoom = 1.5;
        earlier.center_x = 0.1;
        earlier.center_y = 0.2;
        let mut later = make_segment("later", 0, 1_000, 20_000, 23_000);
        later.zoom = 2.5;
        later.center_x = 0.8;
        later.center_y = 0.9;
        let overlapping = Sequence {
            vertical: false,
            subtitles: Default::default(),
            segments: vec![earlier, later],
            levels: [1.0, 1.0, 1.0],
        };
        let overlap_plan = evaluate_sequence(&overlapping, 1_500);
        assert_eq!(overlap_plan.visible_track, Some(0));
        assert_eq!(overlap_plan.tracks[0].as_ref().unwrap().source_ms, 20_500);
        assert!((overlap_plan.visible_zoom - 2.5).abs() < 1e-6);
        assert_eq!(overlap_plan.visible_center, [0.8, 0.9]);

        // Non-finite and out-of-range centers sanitize to valid normalized bounds.
        let mut invalid = make_segment("invalid", 0, 0, 0, 1_000);
        invalid.center_x = f32::NAN;
        invalid.center_y = 2.5;
        let invalid_seq = Sequence {
            vertical: false,
            subtitles: Default::default(),
            segments: vec![invalid],
            levels: [1.0, 1.0, 1.0],
        };
        assert_eq!(
            evaluate_sequence(&invalid_seq, 200).visible_center,
            [0.5, 1.0]
        );
    }

    #[test]
    fn framing_supports_horizontal_pan_and_vertical_shorts_crop() {
        // Horizontal 16:9 zoomed 2x inside 800x600 pans across the full excess crop.
        let top_left = framing(800.0, 600.0, Some((1920, 1080)), 2.0, false, [0.0, 0.0]);
        assert!((top_left.frame.w - 800.0).abs() < 1e-3);
        assert!((top_left.frame.h - 450.0).abs() < 1e-3);
        assert!((top_left.video.x - 0.0).abs() < 1e-3);
        assert!((top_left.video.y - 0.0).abs() < 1e-3);

        let bottom_right = framing(800.0, 600.0, Some((1920, 1080)), 2.0, false, [1.0, 1.0]);
        assert!((bottom_right.video.x - (-800.0)).abs() < 1e-3);
        assert!((bottom_right.video.y - (-450.0)).abs() < 1e-3);

        let offset = framing(800.0, 600.0, Some((1920, 1080)), 2.0, false, [0.25, 0.75]);
        assert!((offset.video.x - (-200.0)).abs() < 1e-3);
        assert!((offset.video.y - (-337.5)).abs() < 1e-3);

        // Vertical 9:16 Shorts canvas with landscape 16:9 source fills height and pans X at 1x.
        let v_left = framing(800.0, 600.0, Some((1920, 1080)), 1.0, true, [0.0, 0.5]);
        let expected_w = 600.0 * (1920.0 / 1080.0);
        assert!((v_left.frame.x - 231.25).abs() < 1e-3);
        assert!((v_left.frame.y - 0.0).abs() < 1e-3);
        assert!((v_left.frame.w - 337.5).abs() < 1e-3);
        assert!((v_left.frame.h - 600.0).abs() < 1e-3);
        assert!((v_left.video.w - expected_w).abs() < 1e-2);
        assert!((v_left.video.h - 600.0).abs() < 1e-3);
        assert!((v_left.video.x - 0.0).abs() < 1e-3);
        assert!((v_left.video.y - 0.0).abs() < 1e-3);

        let v_right = framing(800.0, 600.0, Some((1920, 1080)), 1.0, true, [1.0, 0.5]);
        assert!((v_right.video.x - (337.5 - expected_w)).abs() < 1e-2);
        assert!((v_right.video.y - 0.0).abs() < 1e-3);

        // At 2x zoom in vertical mode, both axes expand and pan by center.
        let v_zoom = framing(800.0, 600.0, Some((1920, 1080)), 2.0, true, [0.25, 0.75]);
        assert!((v_zoom.video.w - expected_w * 2.0).abs() < 1e-2);
        assert!((v_zoom.video.h - 1200.0).abs() < 1e-3);
        assert!((v_zoom.video.x - (337.5 - expected_w * 2.0) * 0.25).abs() < 1e-2);
        assert!((v_zoom.video.y - (-450.0)).abs() < 1e-3);

        // Source taller than 9:16 fills width and pans vertically at 1x.
        let v_tall = framing(800.0, 600.0, Some((900, 2000)), 1.0, true, [0.5, 1.0]);
        assert!((v_tall.video.w - 337.5).abs() < 1e-3);
        assert!((v_tall.video.h - 750.0).abs() < 1e-3);
        assert!((v_tall.video.x - 0.0).abs() < 1e-3);
        assert!((v_tall.video.y - (-150.0)).abs() < 1e-3);

        // Vertical mode with unknown intrinsic size still reserves the 9:16 canvas and sanitizes center.
        let v_unknown = framing(800.0, 600.0, None, 2.0, true, [f32::NAN, -1.0]);
        assert!((v_unknown.frame.w - 337.5).abs() < 1e-3);
        assert!((v_unknown.frame.h - 600.0).abs() < 1e-3);
        assert!((v_unknown.video.x - (-168.75)).abs() < 1e-3);
        assert!((v_unknown.video.y - 0.0).abs() < 1e-3);
    }

    #[test]
    fn edit_player_sync_updates_framing_presentation_bounds_and_resets_on_clear() {
        let mut seg = make_segment("clip", 0, 0, 1_000, 5_000);
        seg.zoom = 2.0;
        seg.center_x_keys = vec![
            Keyframe {
                offset_ms: 0,
                value: 0.2,
            },
            Keyframe {
                offset_ms: 4_000,
                value: 0.8,
            },
        ];
        seg.center_y = 0.3;

        let mut sequence = Sequence {
            vertical: false,
            subtitles: Default::default(),
            segments: vec![seg],
            levels: [1.0, 1.0, 1.0],
        };

        let mut monitor = EditPlayer::default();
        monitor.sync(&sequence, 1_000, false, None, 1, None);
        monitor.intrinsic_size = Some((1920, 1080));
        assert!((monitor.center[0] - 0.35).abs() < 1e-6);
        assert!((monitor.center[1] - 0.3).abs() < 1e-6);
        assert!(!monitor.vertical);
        let horiz_pres = monitor.presentation();
        let horiz_bounds = monitor.picture_bounds(800.0, 600.0);
        assert!((horiz_bounds[0] - 0.0).abs() < 1e-3);
        assert!((horiz_bounds[1] - 75.0).abs() < 1e-3);
        assert!((horiz_bounds[2] - 800.0).abs() < 1e-3);
        assert!((horiz_bounds[3] - 450.0).abs() < 1e-3);

        // Scrubbing changes animated center and invalidates presentation equality.
        monitor.sync(&sequence, 3_000, false, None, 1, None);
        assert!((monitor.center[0] - 0.65).abs() < 1e-6);
        assert!(monitor.presentation() != horiz_pres);

        // Switching to vertical Shorts mode updates presentation and 9:16 picture bounds.
        let before_vertical = monitor.presentation();
        sequence.vertical = true;
        monitor.sync(&sequence, 3_000, false, None, 1, None);
        assert!(monitor.vertical);
        assert!(monitor.presentation() != before_vertical);
        let vert_bounds = monitor.picture_bounds(800.0, 600.0);
        assert!((vert_bounds[0] - 231.25).abs() < 1e-3);
        assert!((vert_bounds[1] - 0.0).abs() < 1e-3);
        assert!((vert_bounds[2] - 337.5).abs() < 1e-3);
        assert!((vert_bounds[3] - 600.0).abs() < 1e-3);

        monitor.clear();
        assert_eq!(monitor.center, DEFAULT_CENTER);
        assert!(!monitor.vertical);
    }
}
