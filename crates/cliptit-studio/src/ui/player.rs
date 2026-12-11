use super::*;
use std::{
    path::Path,
    time::{Duration, Instant},
};

/// Fast poll interval while priming a live native player so startup finishes in tens of milliseconds.
const PRIME_POLL_INTERVAL: Duration = Duration::from_millis(16);
/// Maximum time after `AVPlayer` reaches ready state to wait for the first decoded video frame.
const PRIME_FRAME_WAIT: Duration = Duration::from_millis(300);
/// Hard cap on startup priming when a headless or stalled runtime never leaves `Loading`.
const PRIME_LOAD_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Prime {
    Idle,
    Active {
        started_at: Instant,
        ready_at: Option<Instant>,
    },
}

pub(super) struct Preview {
    path: Option<String>,
    last_seek_revision: u64,
    pending_seek: Option<u64>,
    prime: Prime,
    error: Option<String>,
    /// Reverse playback drives the decoder with seeks from the core clock,
    /// because the native player ignores negative rates.
    reverse: bool,
    /// The last source time sent to the decoder during reverse playback.
    reverse_shown: Option<u64>,
}

impl Default for Preview {
    fn default() -> Self {
        Self {
            path: None,
            last_seek_revision: u64::MAX,
            pending_seek: None,
            prime: Prime::Idle,
            error: None,
            reverse: false,
            reverse_shown: None,
        }
    }
}

impl Preview {
    pub(super) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub(super) fn is_priming(&self) -> bool {
        matches!(self.prime, Prime::Active { .. })
    }
}

pub(super) fn wake_interval(s: &State) -> Duration {
    // A frame step that waits for decoded timestamps lands from a core worker.
    if s.preview.is_priming() || s.snapshot.transport.frame_step_pending != 0 {
        PRIME_POLL_INTERVAL
    } else if s.snapshot.transport.playing {
        Duration::from_millis(33)
    } else {
        Duration::from_millis(120)
    }
}

pub(super) fn sync(s: &mut State) -> bool {
    let mut changed = false;
    if s.preview.path != s.snapshot.project.media_path {
        if s.preview.error.is_some() && s.error == s.preview.error {
            s.error = None;
        }
        s.preview.path = s.snapshot.project.media_path.clone();
        s.preview.error = None;
        s.preview.last_seek_revision = u64::MAX;
        s.preview.pending_seek = None;
        s.preview.prime = Prime::Idle;
        s.preview.reverse = false;
        s.preview.reverse_shown = None;
        s.player = s.preview.path.clone().map(|path| open_player(&path, s));
        changed = true;
    }
    // The core clock runs reverse playback; the decoder follows with seeks.
    let external_clock = s.player.is_some() && s.snapshot.transport.rate >= 0.0;
    if s.snapshot.transport.external_clock != external_clock {
        s.dispatch(json!({"command":"set_transport_clock","external":external_clock}));
        changed = true;
    }
    let Some(player) = s.player.clone() else {
        return changed;
    };
    if let PlayerState::Failed(raw_error) = player.state() {
        s.preview.prime = Prime::Idle;
        let message = format_preview_error(s.preview.path.as_deref(), &raw_error);
        if s.preview.error.as_deref() != Some(message.as_str()) {
            s.preview.error = Some(message.clone());
            s.error = Some(message);
            changed = true;
        } else if s.error.is_none() {
            s.error = Some(message);
            changed = true;
        }
        if s.snapshot.transport.playing {
            let _ = s.engine.execute_json(json!({"command":"pause"}));
            changed = true;
        }
        return changed;
    }
    if s.preview.error.is_some() {
        if s.error == s.preview.error {
            s.error = None;
        }
        s.preview.error = None;
        changed = true;
    }
    changed |= sync_frame_rate(s, &player);
    if handle_priming(s, &player) {
        return true;
    }
    sync_transport(s, &player);
    changed
}

/// Report the decoder's nominal frame rate to the core. Media frame steps use
/// decoded timestamps and fall back to this rate only when those are unavailable.
fn sync_frame_rate(s: &mut State, player: &Player) -> bool {
    let Some(frame_rate) = player
        .frame_duration()
        .map(|seconds| 1.0 / seconds)
        .filter(|fps| fps.is_finite() && (1.0..=1_000.0).contains(fps))
    else {
        return false;
    };
    if s.snapshot
        .transport
        .frame_rate
        .is_some_and(|known| (known - frame_rate).abs() < 1e-6)
    {
        return false;
    }
    s.dispatch(json!({"command":"set_frame_rate","frame_rate":frame_rate}));
    true
}

fn open_player(path: &str, s: &mut State) -> Player {
    let player = Player::file(path);
    player.set_looping(false);
    if let Some(wake) = &s.waker {
        player.set_waker(wake.clone());
    }
    if s.snapshot.transport.playing {
        player.set_muted(false);
        s.preview.prime = Prime::Idle;
    } else {
        // Start a muted live AVPlayer on open instead of letting Rune take its
        // paused poster path. Rune's macOS poster generator decodes with zero
        // time tolerance, which fails with AVErrorNoImageAtTime ("Cannot Open")
        // whenever time 0 falls inside a leading empty edit list (common on
        // Twitch HLS-to-MP4 remuxes) or when seeking past the last video frame.
        player.set_muted(true);
        player.set_rate(1.0);
        let target = s.snapshot.transport.position_ms;
        if target > 0 {
            player.seek(target as f64 / 1000.0);
        }
        player.play();
        s.preview.last_seek_revision = s.snapshot.transport.seek_revision;
        s.preview.prime = Prime::Active {
            started_at: Instant::now(),
            ready_at: None,
        };
    }
    player
}

fn handle_priming(s: &mut State, player: &Player) -> bool {
    let Prime::Active {
        started_at,
        mut ready_at,
    } = s.preview.prime
    else {
        return false;
    };
    if s.snapshot.transport.playing {
        // Priming advances the decoder while muted. Restore the requested source
        // time before exposing that decoder to normal playback and clock sync.
        let target = s.snapshot.transport.position_ms;
        player.seek(target as f64 / 1000.0);
        s.preview.last_seek_revision = s.snapshot.transport.seek_revision;
        s.preview.pending_seek = Some(target);
        s.preview.prime = Prime::Idle;
        player.set_muted(false);
        return false;
    }
    let new_seek = s.preview.last_seek_revision != s.snapshot.transport.seek_revision;
    if new_seek {
        let target = s.snapshot.transport.position_ms;
        player.seek(target as f64 / 1000.0);
        s.preview.last_seek_revision = s.snapshot.transport.seek_revision;
        ready_at = None;
    }
    let now = Instant::now();
    let ready = !matches!(player.state(), PlayerState::Loading);
    if ready {
        let since_ready = *ready_at.get_or_insert(now);
        let frame_landed = !new_seek && !player.is_seeking() && player.presented_time().is_some();
        let ended = matches!(player.state(), PlayerState::Ended);
        if frame_landed
            || ended
            || now.saturating_duration_since(since_ready) >= PRIME_FRAME_WAIT
            || now.saturating_duration_since(started_at) >= PRIME_LOAD_TIMEOUT
        {
            finish_priming_paused(s, player);
            return true;
        }
    } else if now.saturating_duration_since(started_at) >= PRIME_LOAD_TIMEOUT {
        finish_priming_paused(s, player);
        return true;
    }
    s.preview.prime = Prime::Active {
        started_at,
        ready_at,
    };
    true
}

fn finish_priming_paused(s: &mut State, player: &Player) {
    let target = s.snapshot.transport.position_ms;
    s.preview.prime = Prime::Idle;
    player.pause();
    player.set_muted(false);
    player.set_rate(s.snapshot.transport.rate as f32);
    player.seek(target as f64 / 1000.0);
    s.preview.last_seek_revision = s.snapshot.transport.seek_revision;
    s.preview.pending_seek = Some(target);
}

fn seek_landed(player: &Player, target_ms: u64, rate: f64, playing: bool) -> bool {
    let player_ms = (player.time().max(0.0) * 1000.0).round() as u64;
    let effective_target = player
        .duration()
        .filter(|duration| duration.is_finite() && *duration > 0.0)
        .map(|duration| target_ms.min((duration * 1000.0).round() as u64))
        .unwrap_or(target_ms);
    seek_position_reached(player_ms, effective_target, rate, playing)
}

fn seek_position_reached(player_ms: u64, target_ms: u64, rate: f64, playing: bool) -> bool {
    let tolerance = (150.0 * rate.max(1.0)).round() as u64;
    if player_ms.abs_diff(target_ms) <= tolerance {
        return true;
    }
    // The caller waits for Rune to complete the seek. Playback may then advance
    // arbitrarily far before the UI polls again (for example during a window drag).
    playing && player_ms >= target_ms
}

/// Show the core position during reverse playback. One exact seek runs at a
/// time, so the picture updates as fast as the decoder can seek.
fn sync_reverse(s: &mut State, player: &Player) {
    let transport = &s.snapshot.transport;
    s.preview.reverse = true;
    s.preview.pending_seek = None;
    s.preview.last_seek_revision = transport.seek_revision;
    if player.is_playing() {
        player.pause();
    }
    let target = transport.position_ms;
    if !player.is_seeking() && s.preview.reverse_shown != Some(target) {
        player.seek(target as f64 / 1000.0);
        s.preview.reverse_shown = Some(target);
    }
}

fn sync_transport(s: &mut State, player: &Player) {
    if s.snapshot.transport.rate < 0.0 {
        sync_reverse(s, player);
        return;
    }
    if s.preview.reverse {
        // Leave reverse on the exact core frame before the decoder clock resumes.
        s.preview.reverse = false;
        s.preview.reverse_shown = None;
        let target = s.snapshot.transport.position_ms;
        player.seek(target as f64 / 1000.0);
        s.preview.last_seek_revision = s.snapshot.transport.seek_revision;
        s.preview.pending_seek = Some(target);
    }
    let transport = &s.snapshot.transport;
    let new_seek = s.preview.last_seek_revision != transport.seek_revision;
    if new_seek {
        let target = transport.position_ms;
        player.seek(target as f64 / 1000.0);
        s.preview.last_seek_revision = transport.seek_revision;
        s.preview.pending_seek = Some(target);
    }
    if !new_seek
        && !player.is_seeking()
        && s.preview
            .pending_seek
            .is_some_and(|target| seek_landed(player, target, transport.rate, transport.playing))
    {
        s.preview.pending_seek = None;
    }
    player.set_rate(transport.rate as f32);
    let ended = matches!(player.state(), PlayerState::Ended)
        && !new_seek
        && s.preview.pending_seek.is_none();
    if ended && transport.playing {
        let _ = s.engine.execute_json(json!({"command":"pause"}));
        let _ = s.engine.execute_json(json!({
            "command": "sync_position",
            "position_ms": s.snapshot.project.duration_ms,
            "seek_revision": transport.seek_revision
        }));
        return;
    }
    // Start playback without waiting for a paused seek's pixel buffer. When a
    // seek lands inside an empty leading edit segment (for example 0.000 s on a
    // VOD whose video track starts at 0.016 s), AVPlayer will not emit a paused
    // frame until playback advances; Rune queues play behind the active seek.
    if transport.playing && !player.is_playing() && !ended {
        player.play();
    }
    if !transport.playing && player.is_playing() {
        player.pause();
    }
    if player.is_playing() && !player.is_seeking() && !new_seek && s.preview.pending_seek.is_none()
    {
        let ms = (player.time().max(0.0) * 1000.0).round() as u64;
        let _ = s.engine.execute_json(json!({
            "command": "sync_position",
            "position_ms": ms.min(s.snapshot.project.duration_ms),
            "seek_revision": transport.seek_revision
        }));
    }
}

pub(super) fn format_preview_error(media_path: Option<&str>, raw_error: &str) -> String {
    let raw = raw_error.trim();
    let Some(path_str) = media_path else {
        return format!("Video preview failed: {raw}.");
    };
    let path = Path::new(path_str);
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or(path_str);
    match std::fs::metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return format!(
                "Video preview unavailable: {name} was not found. Re-import or locate the media file."
            );
        }
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            return format!(
                "Video preview unavailable: permission denied reading {name}. Check file permissions and re-open."
            );
        }
        Err(err) => {
            return format!("Video preview unavailable: could not access {name} ({err}).");
        }
        Ok(meta) if !meta.is_file() => {
            return format!(
                "Video preview unavailable: {name} is not a regular file. Choose a media file instead."
            );
        }
        Ok(meta) if meta.len() == 0 => {
            return format!(
                "Video preview unavailable: {name} is empty (0 bytes). Re-import or re-download the source."
            );
        }
        Ok(_) => {}
    }
    let ext = path
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| value.to_ascii_lowercase());
    if matches!(
        ext.as_deref(),
        Some("mkv" | "webm" | "mka" | "ogg" | "oga" | "ogv" | "opus" | "ts" | "flv")
    ) {
        return format!(
            "Video preview cannot play {name} directly ({raw}). Import through Local media to build an H.264/AAC MP4 preview."
        );
    }
    if raw.eq_ignore_ascii_case("Cannot Open") || raw.contains("Cannot Open") {
        return format!(
            "Video preview could not open {name} ({raw}). Verify the file is a complete H.264/AAC MP4, or re-import through Local media."
        );
    }
    format!("Video preview failed for {name}: {raw}.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn play_during_priming_restores_the_source_seek_before_clock_sync() {
        let mut state = State::from_boot(Boot {
            engine: Engine::demo(),
            server: None,
            settings_path: PathBuf::from("unused-preview-prime-settings.json"),
            startup_error: None,
        });
        state.snapshot.transport.position_ms = 12_345;
        state.snapshot.transport.seek_revision = 7;
        state.snapshot.transport.playing = true;
        state.preview.last_seek_revision = 6;
        state.preview.prime = Prime::Active {
            started_at: Instant::now(),
            ready_at: None,
        };
        let player = Player::file("unused-preview-prime.mp4");
        assert!(!handle_priming(&mut state, &player));
        assert!(!state.preview.is_priming());
        assert_eq!(state.preview.pending_seek, Some(12_345));
        assert_eq!(state.preview.last_seek_revision, 7);
        assert_eq!(state.snapshot.transport.position_ms, 12_345);
    }

    #[test]
    fn pending_frame_steps_poll_fast_until_the_core_moves_the_playhead() {
        let mut state = State::from_boot(Boot {
            engine: Engine::demo(),
            server: None,
            settings_path: PathBuf::from("unused-preview-step-settings.json"),
            startup_error: None,
        });
        assert_eq!(wake_interval(&state), Duration::from_millis(120));
        state.snapshot.transport.frame_step_pending = 1;
        assert_eq!(wake_interval(&state), PRIME_POLL_INTERVAL);
    }

    #[test]
    fn completed_playing_seek_can_advance_during_a_long_poll_gap() {
        assert!(seek_position_reached(13_000, 10_000, 1.0, true));
        assert!(seek_position_reached(20_000, 10_000, 4.0, true));
        assert!(!seek_position_reached(9_000, 10_000, 1.0, true));
        assert!(!seek_position_reached(13_000, 10_000, 1.0, false));
        assert!(seek_position_reached(10_100, 10_000, 1.0, false));
    }

    #[test]
    fn preview_error_diagnoses_missing_empty_and_unsupported_files() {
        let missing = std::env::temp_dir().join(format!(
            "cliptit-missing-preview-{}.mp4",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&missing);
        let msg = format_preview_error(Some(&missing.to_string_lossy()), "Cannot Open");
        assert!(msg.contains("was not found"));
        assert!(msg.contains("Re-import"));

        let empty =
            std::env::temp_dir().join(format!("cliptit-empty-preview-{}.mp4", std::process::id()));
        std::fs::write(&empty, b"").unwrap();
        let msg = format_preview_error(Some(&empty.to_string_lossy()), "Cannot Open");
        assert!(msg.contains("empty (0 bytes)"));
        let _ = std::fs::remove_file(&empty);

        let mkv = std::env::temp_dir().join(format!(
            "cliptit-unsupported-preview-{}.mkv",
            std::process::id()
        ));
        std::fs::write(&mkv, b"fake mkv").unwrap();
        let msg = format_preview_error(Some(&mkv.to_string_lossy()), "unsupported");
        assert!(msg.contains("Local media"));
        assert!(msg.contains("H.264/AAC MP4"));
        let _ = std::fs::remove_file(&mkv);

        let mp4 = std::env::temp_dir().join(format!(
            "cliptit-corrupt-preview-{}.mp4",
            std::process::id()
        ));
        std::fs::write(&mp4, b"not a valid mp4").unwrap();
        let msg = format_preview_error(Some(&mp4.to_string_lossy()), "Cannot Open");
        assert!(msg.contains("Cannot Open"));
        assert!(msg.contains("Local media"));
        let _ = std::fs::remove_file(&mp4);
    }

    #[test]
    fn viewer_shows_actionable_preview_error_instead_of_blank_surface() {
        let mut state = State::from_boot(Boot {
            engine: Engine::demo(),
            server: None,
            settings_path: PathBuf::from("unused-preview-error-settings.json"),
            startup_error: None,
        });
        state.preview.error = Some(
            "Video preview could not open source.mp4 (Cannot Open). Verify the file is a complete H.264/AAC MP4, or re-import through Local media."
                .into(),
        );
        let mut runtime = rune::Runtime::new(
            state,
            |s, _| workspace::viewer(s, 720.0, 520.0),
            (720.0, 520.0),
            rune::Env::new(true, 1.0),
        );
        runtime.frame(0.0);
        let text = runtime
            .elements()
            .into_iter()
            .filter_map(|element| element.text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("PREVIEW FAILED"));
        assert!(text.contains("Video preview could not open"));
        assert!(text.contains("re-import through Local media"));
        assert!(runtime.find("video-viewer").is_some());
        assert!(runtime.find("video-preview-error").is_some());
        assert!(runtime.find("viewer-import").is_some());
    }
}
