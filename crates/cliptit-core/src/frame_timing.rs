//! Exact frame steps from decoded video timestamps.
//!
//! Variable frame rate media has no constant frame spacing, so `step_frames`
//! on a media source needs the real presentation times of nearby frames. A
//! worker thread reads the video packet timestamps of one bounded source
//! window with ffprobe (argument arrays, local files only). The engine keeps a
//! bounded timestamp window per source and resolves steps against it. A step
//! that needs timestamps outside the window waits in
//! `transport.frame_step_pending` until the scan finishes, so a command never
//! blocks on the helper. Seek, play, and a source change cancel a waiting step.
//!
//! A scan trusts its window only up to the decode timestamp (DTS) of the last
//! packet it read. Packets arrive in decode order with rising DTS and every
//! PTS is at least its DTS, so no unread frame can show at or before that
//! time. With B-frames the scan reads further until this bound passes the
//! window end.
//!
//! The cache belongs to one file version. A step compares the file length,
//! modification time, and (on Unix) inode with the cached ones and starts over
//! when they differ. A scan checks the same identity before and after it runs.
//!
//! Source time is integer milliseconds from the container origin
//! (`format.start_time`), the same origin as the media player and the
//! transcript. A frame is reached at the first integer millisecond that shows
//! it: `ceil(pts - origin)`.

use crate::{
    CoreError,
    engine::{DEFAULT_FRAME_RATE, Engine, FrameStepTiming, State, step_frame_position},
};
use serde_json::Value;
use std::{
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant, SystemTime},
};

/// First scan length around the playhead.
const BASE_SPAN_MS: u64 = 2_000;
/// Longest single scan. Longer steps continue from the end of each scan.
const MAX_SPAN_MS: u64 = 60_000;
/// First extra read past the window end. B-frames arrive in decode order, so
/// frames before the end can follow a packet past it. A scan that has not read
/// past the end in decode order retries with a margin four times larger.
const REORDER_MARGIN_MS: u64 = 1_000;
/// Largest reorder margin. A scan that still ends short trusts less of its window.
const MAX_REORDER_MS: u64 = 64_000;
/// Most frame times kept for one source.
const MAX_FRAMES: usize = 20_000;
/// Prefetch the next window when fewer known frames remain in the step direction.
const PREFETCH_FRAMES: usize = 8;
/// Scans in a row that may add no coverage before a step falls back to the nominal rate.
const MAX_IDLE_SCANS: u32 = 3;
const SCAN_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_OUTPUT_BYTES: u64 = 32 << 20;

/// The source that a frame index or scan belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MediaKey {
    generation: u64,
    path: String,
}

/// The version of a media file on disk. A change means new frame times.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FileIdentity {
    len: u64,
    modified: Option<SystemTime>,
    inode: u64,
}

fn file_identity(path: &str) -> Option<FileIdentity> {
    let metadata = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(&metadata);
    #[cfg(not(unix))]
    let inode = 0;
    Some(FileIdentity {
        len: metadata.len(),
        modified: metadata.modified().ok(),
        inode,
    })
}

/// Every reachable frame time in `from_ms..=to_ms` is known. `from_ms == 0`
/// covers the file start. `to_ms == None` covers the end of the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Coverage {
    pub from_ms: u64,
    pub to_ms: Option<u64>,
}

impl Coverage {
    fn contains(&self, ms: u64) -> bool {
        self.from_ms <= ms && self.to_ms.is_none_or(|to| to >= ms)
    }
}

/// Media timing that does not change while a source is open.
#[derive(Clone, Copy, Debug)]
struct Origin {
    /// `format.start_time` in microseconds.
    start_us: i64,
    /// Video stream time base.
    num: i64,
    den: i64,
}

#[derive(Debug)]
struct FrameIndex {
    key: MediaKey,
    /// The file version that the frame times come from.
    identity: Option<FileIdentity>,
    program: Option<PathBuf>,
    origin: Option<Origin>,
    /// Sorted, unique source milliseconds inside `coverage`.
    frames: Vec<u64>,
    coverage: Option<Coverage>,
    /// Decoded timestamps are not available for this source.
    nominal_reason: Option<String>,
}

#[derive(Clone, Copy, Debug)]
struct Pending {
    /// The step counts from the frame shown at this source time.
    anchor_ms: u64,
    frames: i64,
    span_ms: u64,
    idle_scans: u32,
}

/// Engine state for frame steps. One scan runs at a time.
#[derive(Debug, Default)]
pub(crate) struct FrameSteps {
    index: Option<FrameIndex>,
    pending: Option<Pending>,
    scan: Option<u64>,
    next_scan: u64,
    edit_step: Option<EditStep>,
}

/// A source window to scan. `end_ms` is the last trusted millisecond.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Window {
    pub start_ms: u64,
    pub end_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Target(u64),
    /// Not enough frames are known. Count from `anchor_ms` after scanning `scan`.
    Partial {
        anchor_ms: u64,
        frames: i64,
        scan: Window,
    },
    Scan(Window),
}

struct Scanned {
    origin: Origin,
    frames: Vec<u64>,
    coverage: Coverage,
}

/// Find the source time `frames` frames away from the frame shown at
/// `position_ms`, using only frame times inside `coverage`.
pub(crate) fn resolve(
    frames: &[u64],
    coverage: Option<Coverage>,
    position_ms: u64,
    steps: i64,
    duration_ms: u64,
    span_ms: u64,
) -> Outcome {
    if steps == 0 {
        return Outcome::Target(position_ms.min(duration_ms));
    }
    let known = coverage.filter(|coverage| coverage.contains(position_ms));
    if steps > 0 {
        let Some(coverage) = known else {
            return Outcome::Scan(Window {
                start_ms: position_ms,
                end_ms: position_ms.saturating_add(span_ms),
            });
        };
        let wanted = steps.unsigned_abs() as usize;
        let lo = frames.partition_point(|&frame| frame <= position_ms);
        let hi = coverage.to_ms.map_or(frames.len(), |to| {
            frames.partition_point(|&frame| frame <= to)
        });
        let after = &frames[lo..hi];
        if after.len() >= wanted {
            return Outcome::Target(after[wanted - 1].min(duration_ms));
        }
        let Some(to) = coverage.to_ms else {
            // End of file: stay on the last frame.
            return Outcome::Target(
                after
                    .last()
                    .copied()
                    .unwrap_or(position_ms)
                    .min(duration_ms),
            );
        };
        let scan = Window {
            start_ms: to,
            end_ms: to.saturating_add(span_ms),
        };
        return match after.last() {
            Some(&anchor_ms) => Outcome::Partial {
                anchor_ms,
                frames: (wanted - after.len()) as i64,
                scan,
            },
            None => Outcome::Scan(scan),
        };
    }
    let Some(coverage) = known else {
        return Outcome::Scan(Window {
            start_ms: position_ms.saturating_sub(span_ms),
            end_ms: position_ms,
        });
    };
    let wanted = steps.unsigned_abs() as usize;
    let lo = frames.partition_point(|&frame| frame < coverage.from_ms);
    let hi = frames.partition_point(|&frame| frame <= position_ms);
    let upto = &frames[lo..hi];
    // At the file start, source time 0 counts as a frame before the first picture.
    let virtual_zero = coverage.from_ms == 0 && upto.first() != Some(&0);
    let count = upto.len() + usize::from(virtual_zero);
    let at = |index: usize| {
        if virtual_zero {
            if index == 0 { 0 } else { upto[index - 1] }
        } else {
            upto[index]
        }
    };
    if count > wanted {
        return Outcome::Target(at(count - 1 - wanted).min(duration_ms));
    }
    if coverage.from_ms == 0 {
        return Outcome::Target(0);
    }
    let scan = Window {
        start_ms: coverage.from_ms.saturating_sub(span_ms),
        end_ms: coverage.from_ms,
    };
    if upto.len() > 1 {
        Outcome::Partial {
            anchor_ms: upto[0],
            frames: -((wanted - (upto.len() - 1)) as i64),
            scan,
        }
    } else {
        Outcome::Scan(scan)
    }
}

fn span_for(steps: i64) -> u64 {
    // About two frames per step at 30 fps keeps long steps to few scans.
    steps
        .unsigned_abs()
        .saturating_mul(67)
        .clamp(BASE_SPAN_MS, MAX_SPAN_MS)
}

impl FrameIndex {
    fn new(key: MediaKey, identity: Option<FileIdentity>, program: Option<PathBuf>) -> Self {
        let nominal_reason = program
            .is_none()
            .then(|| "ffprobe was not found, so frame steps use the nominal frame rate".into());
        Self {
            key,
            identity,
            program,
            origin: None,
            frames: Vec::new(),
            coverage: None,
            nominal_reason,
        }
    }

    /// Add a scanned window. Return true when the coverage grew.
    fn merge(&mut self, scanned: Scanned, near_ms: u64) -> bool {
        self.origin = Some(scanned.origin);
        let new = scanned.coverage;
        let before = self.coverage;
        let joined = before.filter(|old| {
            new.from_ms <= old.to_ms.unwrap_or(u64::MAX)
                && old.from_ms <= new.to_ms.unwrap_or(u64::MAX)
        });
        match joined {
            Some(old) => {
                self.coverage = Some(Coverage {
                    from_ms: old.from_ms.min(new.from_ms),
                    to_ms: old.to_ms.zip(new.to_ms).map(|(a, b)| a.max(b)),
                });
                self.frames.extend(scanned.frames);
                self.frames.sort_unstable();
                self.frames.dedup();
            }
            None => {
                self.coverage = Some(new);
                self.frames = scanned.frames;
            }
        }
        self.trim(near_ms);
        self.coverage != before
    }

    /// Keep at most `MAX_FRAMES` frame times around `near_ms`.
    fn trim(&mut self, near_ms: u64) {
        let len = self.frames.len();
        if len <= MAX_FRAMES {
            return;
        }
        let Some(coverage) = self.coverage.as_mut() else {
            return;
        };
        let center = self.frames.partition_point(|&frame| frame <= near_ms);
        let hi = center.saturating_add(MAX_FRAMES / 2).clamp(MAX_FRAMES, len);
        let lo = hi - MAX_FRAMES;
        if lo > 0 {
            coverage.from_ms = self.frames[lo];
        }
        if hi < len {
            coverage.to_ms = Some(self.frames[hi - 1]);
        }
        self.frames.truncate(hi);
        self.frames.drain(..lo);
    }

    /// A window to read before the next step in `direction` runs out of known frames.
    fn prefetch(&self, position_ms: u64, direction: i64) -> Option<Window> {
        let coverage = self.coverage?;
        if self.nominal_reason.is_some() || !coverage.contains(position_ms) {
            return None;
        }
        if direction > 0 {
            let to = coverage.to_ms?;
            let left = self.frames.partition_point(|&frame| frame <= to)
                - self.frames.partition_point(|&frame| frame <= position_ms);
            (left < PREFETCH_FRAMES).then_some(Window {
                start_ms: to,
                end_ms: to.saturating_add(BASE_SPAN_MS),
            })
        } else {
            if coverage.from_ms == 0 {
                return None;
            }
            let left = self.frames.partition_point(|&frame| frame < position_ms);
            (left < PREFETCH_FRAMES).then_some(Window {
                start_ms: coverage.from_ms.saturating_sub(BASE_SPAN_MS),
                end_ms: coverage.from_ms,
            })
        }
    }
}

fn media_key(state: &State) -> Option<MediaKey> {
    state.project.media_path.as_ref().map(|path| MediaKey {
        generation: state.generation,
        path: path.clone(),
    })
}

fn set_pending(state: &mut State, pending: Option<Pending>) {
    state.transport.frame_step_pending = pending.map_or(0, |pending| pending.frames);
    state.frame_steps.pending = pending;
}

/// Drop a waiting step. The running scan still fills the cache.
pub(crate) fn cancel_pending(state: &mut State) {
    state.frame_steps.edit_step = None;
    set_pending(state, None);
}

/// Forget the cache and fence running scans after a source change.
pub(crate) fn reset(state: &mut State) {
    state.frame_steps.index = None;
    state.frame_steps.scan = None;
    cancel_pending(state);
}

fn nominal_target(state: &State, anchor_ms: u64, frames: i64) -> u64 {
    let fps = state.transport.frame_rate.unwrap_or(DEFAULT_FRAME_RATE);
    step_frame_position(anchor_ms, frames, fps, state.project.duration_ms)
}

/// Translate a source-frame result back to its original sequence segment.
/// A cut or a new overlay is itself a frame boundary.
#[derive(Clone, Copy, Debug)]
struct EditStep {
    anchor: u64,
    at: u64,
    boundary: u64,
    reverse: bool,
}

impl EditStep {
    fn project(self, target: u64) -> u64 {
        if self.reverse {
            self.at
                .saturating_sub(self.anchor.saturating_sub(target))
                .max(self.boundary)
        } else {
            self.at
                .saturating_add(target.saturating_sub(self.anchor))
                .min(self.boundary)
        }
    }
}

fn edit_step(state: &State, frames: i64) -> Option<(EditStep, bool)> {
    let at = state.editor.as_ref()?.status.position_ms;
    let seq = state.active_sequence()?;
    let reverse = frames < 0;
    let source = seq.source_at(at, reverse);
    let mut boundary = if reverse { 0 } else { seq.duration_ms() };
    let sample = if reverse { at.saturating_sub(1) } else { at };
    let visible = seq
        .segments
        .iter()
        .filter(|x| (x.at_ms..x.at_ms + x.duration_ms()).contains(&sample))
        .map(|x| x.track)
        .max()
        .unwrap_or(0);
    for x in seq.segments.iter().filter(|x| x.track >= visible) {
        for edge in [x.at_ms, x.at_ms + x.duration_ms()] {
            if reverse && edge < at {
                boundary = boundary.max(edge);
            }
            if !reverse && edge > at {
                boundary = boundary.min(edge);
            }
        }
    }
    Some((
        EditStep {
            anchor: source.unwrap_or(at),
            at,
            boundary,
            reverse,
        },
        source.is_some(),
    ))
}

fn apply_target(state: &mut State, target: u64, timing: FrameStepTiming) -> Result<(), CoreError> {
    set_pending(state, None);
    state.transport.playing = false;
    state.transport.frame_step_timing = Some(timing);
    if let Some(editor) = &mut state.editor {
        let Some(step) = state.frame_steps.edit_step.take() else {
            return Ok(());
        };
        editor.status.position_ms = step.project(target);
        return Ok(());
    }
    state.set_position(target, true)
}

impl Engine {
    /// Run `step_frames` under the engine lock. Pauses at once. The playhead
    /// moves now when the frame times are known, or after a scan otherwise.
    pub(crate) fn step_frames_locked(
        &self,
        state: &mut State,
        frames: i64,
    ) -> Result<(), CoreError> {
        state.transport.playing = false;
        let step = edit_step(state, frames);
        let anchor = step.map_or(state.transport.position_ms, |(s, _)| s.anchor);
        if state.frame_steps.pending.is_none() {
            state.frame_steps.edit_step = step.map(|(s, _)| s);
        }
        if let Some((mapping, false)) = step {
            let fps = state.transport.frame_rate.unwrap_or(DEFAULT_FRAME_RATE);
            let target = step_frame_position(
                anchor,
                frames,
                fps,
                state.editor.as_ref().unwrap().status.duration_ms,
            );
            state.frame_steps.edit_step = Some(mapping);
            return apply_target(state, target, FrameStepTiming::Nominal);
        }
        let Some(key) = media_key(state) else {
            let target = nominal_target(state, anchor, frames);
            return apply_target(state, target, FrameStepTiming::Nominal);
        };
        // A step is a user action, so one metadata read per step is cheap. It
        // catches a file replaced at the same path.
        let identity = file_identity(&key.path);
        if state
            .frame_steps
            .index
            .as_ref()
            .is_none_or(|index| index.key != key || index.identity != identity)
        {
            let program = crate::install::find_program("ffprobe", &state.helper_config.search_dirs);
            state.frame_steps.index = Some(FrameIndex::new(key, identity, program));
            // Fence a scan of the old file. Its result cannot reach the new cache.
            state.frame_steps.scan = None;
            set_pending(state, None);
        }
        if let Some(pending) = state.frame_steps.pending {
            // A scan is running. Count this press from the same anchor.
            let frames = pending.frames.saturating_add(frames).clamp(
                -(crate::engine::MAX_FRAME_STEP as i64),
                crate::engine::MAX_FRAME_STEP as i64,
            );
            if frames == 0 {
                // The presses cancel out. Show the anchor frame now, so a zero
                // pending count never leaves a delayed move behind. The running
                // scan still fills the cache but cannot move the playhead.
                return apply_target(
                    state,
                    pending.anchor_ms.min(state.project.duration_ms),
                    FrameStepTiming::Decoded,
                );
            }
            set_pending(state, Some(Pending { frames, ..pending }));
            return Ok(());
        }
        state.frame_steps.edit_step = step.map(|(s, _)| s);
        let pending = Pending {
            anchor_ms: anchor,
            frames,
            span_ms: span_for(frames),
            idle_scans: 0,
        };
        self.advance(state, pending)
    }

    /// Resolve `pending` against the cache. Apply the target, or wait for a scan.
    fn advance(&self, state: &mut State, mut pending: Pending) -> Result<(), CoreError> {
        let duration_ms = state.project.duration_ms;
        let Some(index) = state.frame_steps.index.as_ref() else {
            set_pending(state, None);
            return Ok(());
        };
        if index.nominal_reason.is_some() || pending.idle_scans > MAX_IDLE_SCANS {
            let target = nominal_target(state, pending.anchor_ms, pending.frames);
            return apply_target(state, target, FrameStepTiming::Nominal);
        }
        let window = match resolve(
            &index.frames,
            index.coverage,
            pending.anchor_ms,
            pending.frames,
            duration_ms,
            pending.span_ms,
        ) {
            Outcome::Target(target) => {
                let prefetch = index.prefetch(target, pending.frames.signum());
                apply_target(state, target, FrameStepTiming::Decoded)?;
                if let Some(window) = prefetch
                    && state.frame_steps.scan.is_none()
                {
                    self.start_scan(state, window);
                }
                return Ok(());
            }
            Outcome::Partial {
                anchor_ms,
                frames,
                scan,
            } => {
                pending.anchor_ms = anchor_ms;
                pending.frames = frames;
                pending.idle_scans = 0;
                scan
            }
            Outcome::Scan(scan) => scan,
        };
        set_pending(state, Some(pending));
        if state.frame_steps.scan.is_none() {
            self.start_scan(state, window);
        }
        Ok(())
    }

    fn start_scan(&self, state: &mut State, window: Window) {
        let Some(index) = state.frame_steps.index.as_ref() else {
            return;
        };
        let Some(program) = index.program.clone() else {
            return;
        };
        let key = index.key.clone();
        let identity = index.identity.clone();
        let origin = index.origin;
        let duration_ms = state.project.duration_ms;
        let id = state.frame_steps.next_scan;
        state.frame_steps.next_scan = id.wrapping_add(1);
        state.frame_steps.scan = Some(id);
        let engine = self.clone();
        let spawned = std::thread::Builder::new()
            .name("cliptit-frame-scan".into())
            .spawn(move || {
                let before = file_identity(&key.path);
                let result = scan(&program, Path::new(&key.path), origin, window, duration_ms);
                let after = file_identity(&key.path);
                // The file changed during the scan when either read differs.
                let observed = if before == identity { after } else { before };
                engine.finish_scan(id, &key, observed, result);
            });
        if spawned.is_err() {
            state.frame_steps.scan = None;
            if let Some(index) = state.frame_steps.index.as_mut() {
                index.nominal_reason = Some("Could not start the frame timestamp scan".into());
            }
        }
    }

    fn finish_scan(
        &self,
        id: u64,
        key: &MediaKey,
        observed: Option<FileIdentity>,
        result: Result<Scanned, String>,
    ) {
        let mut state = self.lock();
        if state.frame_steps.scan != Some(id) {
            return;
        }
        state.frame_steps.scan = None;
        if media_key(&state).as_ref() != Some(key) {
            // The media changed without a project replacement. No scan runs now.
            cancel_pending(&mut state);
            return;
        }
        let near_ms = state
            .frame_steps
            .pending
            .map_or(state.transport.position_ms, |pending| pending.anchor_ms);
        let Some(index) = state.frame_steps.index.as_mut() else {
            return;
        };
        if index.identity != observed {
            // The file was replaced during the scan. Drop its frame times and a
            // waiting step that counted from them. The next step starts over.
            let program = index.program.clone();
            *index = FrameIndex::new(key.clone(), observed, program);
            cancel_pending(&mut state);
            state.revision = state.revision.wrapping_add(1);
            return;
        }
        let grew = match result {
            Ok(scanned) => index.merge(scanned, near_ms),
            Err(reason) => {
                index.nominal_reason = Some(reason);
                false
            }
        };
        let Some(mut pending) = state.frame_steps.pending else {
            return;
        };
        if !grew {
            pending.idle_scans += 1;
        }
        pending.span_ms = pending.span_ms.saturating_mul(2).min(MAX_SPAN_MS);
        // A bad target cannot happen here: targets clamp to the duration.
        let _ = self.advance(&mut state, pending);
        state.revision = state.revision.wrapping_add(1);
    }
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_str()
        .and_then(|value| value.parse().ok())
        .or_else(|| value.as_f64())
        .filter(|value| value.is_finite())
}

/// Seconds for an ffprobe interval, from integer microseconds.
fn seconds(us: i64) -> String {
    let sign = if us < 0 { "-" } else { "" };
    let us = us.unsigned_abs();
    format!("{sign}{}.{:06}", us / 1_000_000, us % 1_000_000)
}

fn run(program: &Path, args: &[String]) -> Result<Vec<u8>, String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("Could not run {}: {error}", program.display()))?;
    let stdout = child.stdout.take().ok_or("ffprobe has no output pipe")?;
    let reader = std::thread::spawn(move || {
        let mut output = Vec::new();
        let _ = stdout.take(MAX_OUTPUT_BYTES).read_to_end(&mut output);
        output
    });
    let deadline = Instant::now() + SCAN_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("ffprobe timed out while reading frame timestamps".into());
            }
            Err(error) => return Err(format!("ffprobe failed: {error}")),
        }
    };
    let output = reader.join().map_err(|_| "ffprobe output reader failed")?;
    if !status.success() {
        return Err(format!(
            "ffprobe could not read frame timestamps ({status})"
        ));
    }
    Ok(output)
}

fn probe_origin(program: &Path, path: &Path) -> Result<Origin, String> {
    let args = [
        "-v",
        "error",
        "-protocol_whitelist",
        "file",
        "-select_streams",
        "v:0",
        "-show_entries",
        "format=start_time:stream=time_base",
        "-of",
        "json",
        "-i",
    ]
    .into_iter()
    .map(String::from)
    .chain([path.to_string_lossy().into_owned()])
    .collect::<Vec<_>>();
    let output = run(program, &args)?;
    let value: Value = serde_json::from_slice(&output)
        .map_err(|error| format!("ffprobe returned invalid timing data: {error}"))?;
    let stream = value["streams"]
        .as_array()
        .and_then(|streams| streams.first())
        .ok_or("The source has no video stream, so frame steps use the nominal frame rate")?;
    let (num, den) = stream["time_base"]
        .as_str()
        .and_then(|base| base.split_once('/'))
        .and_then(|(num, den)| Some((num.parse::<i64>().ok()?, den.parse::<i64>().ok()?)))
        .filter(|(num, den)| *num > 0 && *den > 0)
        .ok_or("ffprobe returned no video time base")?;
    let start_us = number(&value["format"]["start_time"])
        .map(|seconds| (seconds * 1_000_000.0).round() as i64)
        .unwrap_or(0);
    Ok(Origin { start_us, num, den })
}

/// Source time of a timestamp, scaled by `1000 * den` per millisecond.
fn scaled(ts: i64, origin: Origin) -> i128 {
    // Exact rational math: ts * num / den seconds, minus the origin.
    i128::from(ts) * i128::from(origin.num) * 1_000_000
        - i128::from(origin.start_us) * i128::from(origin.den)
}

/// The first integer source millisecond that shows a frame with this PTS.
fn frame_ms(pts: i64, origin: Origin) -> u64 {
    let scaled = scaled(pts, origin);
    if scaled <= 0 {
        return 0;
    }
    let per_ms = 1_000 * i128::from(origin.den);
    let ms = (scaled + per_ms - 1) / per_ms;
    u64::try_from(ms).unwrap_or(u64::MAX)
}

/// The last integer source millisecond at or before this DTS. `None` before the origin.
fn decode_ms(dts: i64, origin: Origin) -> Option<u64> {
    let scaled = scaled(dts, origin);
    if scaled < 0 {
        return None;
    }
    u64::try_from(scaled / (1_000 * i128::from(origin.den))).ok()
}

/// Packets of one ffprobe read, in decode order.
struct Packets {
    frames: Vec<u64>,
    keyframe_ms: Option<u64>,
    /// Every frame that shows at or before this millisecond was read.
    /// `None` when no decode timestamp reached source time zero.
    decoded_to_ms: Option<u64>,
    /// At least one packet had a decode timestamp.
    any_dts: bool,
    /// At least one packet was read.
    any: bool,
    /// The output hit the size limit, so later packets are missing.
    truncated: bool,
}

fn read_packets(
    program: &Path,
    path: &Path,
    origin: Origin,
    start_ms: u64,
    end_ms: Option<u64>,
) -> Result<Packets, String> {
    let at = |ms: u64| {
        seconds(
            origin
                .start_us
                .saturating_add((ms as i64).saturating_mul(1_000)),
        )
    };
    let start = if start_ms == 0 {
        String::new()
    } else {
        at(start_ms)
    };
    let end = end_ms.map_or(String::new(), |end_ms| format!("%{}", at(end_ms)));
    // ffprobe prints packet fields in its own order: pts, dts, flags.
    let mut args = [
        "-v",
        "error",
        "-protocol_whitelist",
        "file",
        "-select_streams",
        "v:0",
        "-show_entries",
        "packet=pts,dts,flags",
        "-of",
        "csv=p=0",
    ]
    .into_iter()
    .map(String::from)
    .collect::<Vec<_>>();
    if !start.is_empty() || !end.is_empty() {
        args.push("-read_intervals".into());
        args.push(format!("{start}{end}"));
    }
    args.push("-i".into());
    args.push(path.to_string_lossy().into_owned());
    let output = run(program, &args)?;
    let truncated = output.len() as u64 >= MAX_OUTPUT_BYTES;
    let text = String::from_utf8_lossy(&output);
    let mut lines = text.lines().collect::<Vec<_>>();
    if truncated {
        // The last line can be cut off.
        lines.pop();
    }
    let mut packets = Packets {
        frames: Vec::new(),
        keyframe_ms: None,
        decoded_to_ms: None,
        any_dts: false,
        any: false,
        truncated,
    };
    for line in lines {
        let mut fields = line.split(',');
        let pts = fields.next().and_then(|pts| pts.trim().parse::<i64>().ok());
        let dts = fields.next().and_then(|dts| dts.trim().parse::<i64>().ok());
        let flags = fields.next().unwrap_or("");
        if pts.is_none() && dts.is_none() {
            continue;
        }
        packets.any = true;
        packets.any_dts |= dts.is_some();
        // DTS rises in decode order, so the latest one bounds every unread PTS.
        if let Some(ms) = dts.and_then(|dts| decode_ms(dts, origin)) {
            packets.decoded_to_ms = Some(packets.decoded_to_ms.map_or(ms, |to| to.max(ms)));
        }
        let Some(pts) = pts else {
            continue;
        };
        if flags.contains('D') {
            continue;
        }
        let ms = frame_ms(pts, origin);
        if packets.keyframe_ms.is_none() && flags.contains('K') {
            packets.keyframe_ms = Some(ms);
        }
        packets.frames.push(ms);
    }
    Ok(packets)
}

fn scan(
    program: &Path,
    path: &Path,
    origin: Option<Origin>,
    window: Window,
    duration_ms: u64,
) -> Result<Scanned, String> {
    let origin = match origin {
        Some(origin) => origin,
        None => probe_origin(program, path)?,
    };
    let mut margin = REORDER_MARGIN_MS;
    let (packets, to_eof) = loop {
        let read_end = window.end_ms.saturating_add(margin);
        let to_eof = read_end >= duration_ms;
        let packets = read_packets(
            program,
            path,
            origin,
            window.start_ms,
            (!to_eof).then_some(read_end),
        )?;
        let complete = if to_eof {
            !packets.truncated
        } else {
            // No packet at all: nothing shows in this window.
            !packets.any || packets.decoded_to_ms.is_some_and(|to| to >= window.end_ms)
        };
        if complete {
            let to_eof = to_eof && !packets.truncated;
            break (packets, to_eof);
        }
        if packets.any && !packets.any_dts {
            return Err(
                "ffprobe returned no decode timestamps, so frame steps use the nominal frame rate"
                    .into(),
            );
        }
        if margin >= MAX_REORDER_MS || to_eof {
            break (packets, false);
        }
        margin = margin.saturating_mul(4).min(MAX_REORDER_MS);
    };
    let from_ms = if window.start_ms == 0 {
        0
    } else {
        // Reading starts at the keyframe before the window. Without one the
        // window start is not known to be complete.
        packets
            .keyframe_ms
            .unwrap_or(window.start_ms.saturating_add(1))
    };
    let to_ms = if to_eof {
        None
    } else if !packets.any {
        Some(window.end_ms)
    } else {
        // Trust only what decode order proves complete.
        Some(
            packets
                .decoded_to_ms
                .unwrap_or(0)
                .min(window.end_ms)
                .max(from_ms),
        )
    };
    let coverage = Coverage { from_ms, to_ms };
    let mut frames = packets.frames;
    frames.retain(|&ms| coverage.contains(ms));
    frames.sort_unstable();
    frames.dedup();
    Ok(Scanned {
        origin,
        frames,
        coverage,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subtitle_commands_only_cancel_frame_steps_on_commit() {
        use serde_json::json;
        let engine = crate::Engine::demo();
        engine
            .execute_json(json!({"command":"open_editor","marker_id":"demo-marker-duck"}))
            .unwrap();
        set_pending(
            &mut engine.lock(),
            Some(Pending {
                anchor_ms: 0,
                frames: 1,
                span_ms: BASE_SPAN_MS,
                idle_scans: 0,
            }),
        );
        let set = |style: crate::SubtitleStyle| {
            engine.execute_json(json!({"command":"editor","action":{"op":"subtitles","action":{"op":"set_style","style":style}}}))
        };
        set(crate::SubtitleStyle::default()).unwrap();
        assert_eq!(engine.status().transport.frame_step_pending, 1);
        assert!(
            set(crate::SubtitleStyle {
                size: 0,
                ..Default::default()
            })
            .is_err()
        );
        assert_eq!(engine.status().transport.frame_step_pending, 1);
        set(crate::SubtitleStyle::blue()).unwrap();
        assert_eq!(engine.status().transport.frame_step_pending, 0);
    }

    const VFR: [u64; 4] = [0, 500, 534, 1_000];

    fn all() -> Option<Coverage> {
        Some(Coverage {
            from_ms: 0,
            to_ms: None,
        })
    }

    #[test]
    fn resolves_steps_between_actual_frame_times() {
        let step = |position, steps| resolve(&VFR, all(), position, steps, 1_033, BASE_SPAN_MS);
        assert_eq!(step(0, 1), Outcome::Target(500));
        assert_eq!(step(500, 1), Outcome::Target(534));
        assert_eq!(step(534, 1), Outcome::Target(1_000));
        assert_eq!(step(1_000, 1), Outcome::Target(1_000));
        assert_eq!(step(1_000, -1), Outcome::Target(534));
        assert_eq!(step(534, -2), Outcome::Target(0));
        // Between frames: the frame on screen counts as the current one.
        assert_eq!(step(250, 1), Outcome::Target(500));
        assert_eq!(step(250, -1), Outcome::Target(0));
        assert_eq!(step(700, -1), Outcome::Target(500));
        assert_eq!(step(0, -1), Outcome::Target(0));
        assert_eq!(step(0, 10), Outcome::Target(1_000));
    }

    #[test]
    fn source_zero_counts_before_a_late_first_frame() {
        let frames = [16, 50];
        let step = |position, steps| resolve(&frames, all(), position, steps, 100, BASE_SPAN_MS);
        assert_eq!(step(0, 1), Outcome::Target(16));
        assert_eq!(step(16, -1), Outcome::Target(0));
        assert_eq!(step(50, -5), Outcome::Target(0));
    }

    #[test]
    fn partial_windows_scan_further_and_keep_counting() {
        let coverage = Some(Coverage {
            from_ms: 400,
            to_ms: Some(600),
        });
        assert_eq!(
            resolve(&[500, 534], coverage, 450, 3, 10_000, 2_000),
            Outcome::Partial {
                anchor_ms: 534,
                frames: 1,
                scan: Window {
                    start_ms: 600,
                    end_ms: 2_600
                }
            }
        );
        assert_eq!(
            resolve(&[500, 534], coverage, 560, -3, 10_000, 2_000),
            Outcome::Partial {
                anchor_ms: 500,
                frames: -2,
                scan: Window {
                    start_ms: 0,
                    end_ms: 400
                }
            }
        );
        assert_eq!(
            resolve(&[500, 534], coverage, 700, 1, 10_000, 2_000),
            Outcome::Scan(Window {
                start_ms: 700,
                end_ms: 2_700
            })
        );
        assert_eq!(
            resolve(&[], None, 3_000, -1, 10_000, 2_000),
            Outcome::Scan(Window {
                start_ms: 1_000,
                end_ms: 3_000
            })
        );
    }

    #[test]
    fn frame_times_round_up_with_exact_rational_math() {
        let origin = Origin {
            start_us: 0,
            num: 1,
            den: 15_360,
        };
        assert_eq!(frame_ms(7_680, origin), 500);
        assert_eq!(frame_ms(8_192, origin), 534);
        let shifted = Origin {
            start_us: 1_400_000,
            num: 1,
            den: 90_000,
        };
        assert_eq!(frame_ms(126_000, shifted), 0);
        assert_eq!(frame_ms(129_003, shifted), 34);
        // A decode time bounds frames at or before it, so it rounds down.
        assert_eq!(decode_ms(8_192, origin), Some(533));
        assert_eq!(decode_ms(7_680, origin), Some(500));
        assert_eq!(decode_ms(125_999, shifted), None);
        assert_eq!(decode_ms(129_003, shifted), Some(33));
    }

    #[test]
    fn merge_joins_overlapping_windows_and_trims_far_frames() {
        let key = MediaKey {
            generation: 0,
            path: "a.mp4".into(),
        };
        let origin = Origin {
            start_us: 0,
            num: 1,
            den: 1_000,
        };
        let mut index = FrameIndex::new(key, None, Some("ffprobe".into()));
        let scanned = |from_ms, to_ms: Option<u64>, frames: Vec<u64>| Scanned {
            origin,
            frames,
            coverage: Coverage { from_ms, to_ms },
        };
        assert!(index.merge(scanned(0, Some(100), vec![0, 50, 100]), 0));
        assert!(index.merge(scanned(100, Some(200), vec![100, 150]), 0));
        assert_eq!(index.frames, [0, 50, 100, 150]);
        assert_eq!(
            index.coverage,
            Some(Coverage {
                from_ms: 0,
                to_ms: Some(200)
            })
        );
        assert!(!index.merge(scanned(100, Some(200), vec![100, 150]), 0));
        // A distant window replaces the cache.
        assert!(index.merge(scanned(5_000, None, vec![5_000]), 5_000));
        assert_eq!(index.frames, [5_000]);

        let many = (0..(MAX_FRAMES as u64 * 2)).collect::<Vec<_>>();
        index.merge(scanned(0, None, many), 30_000);
        assert_eq!(index.frames.len(), MAX_FRAMES);
        let coverage = index.coverage.unwrap();
        assert!(coverage.contains(30_000));
        assert_eq!(coverage.from_ms, index.frames[0]);
        assert_eq!(coverage.to_ms, None);
    }
}
