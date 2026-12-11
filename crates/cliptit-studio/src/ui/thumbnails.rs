use cliptit_core::{BoundedCommandOutcome, Snapshot, run_bounded_command};
use rune::{Pixels, Waker};
use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    ffi::OsString,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, Sender, TryRecvError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, UNIX_EPOCH},
};

pub(super) const STRIP_HEIGHT: f32 = 46.0;
pub(super) const TILE_HEIGHT: f32 = 40.0;
const TILE_TARGET_WIDTH: f32 = 72.0;

pub(super) const THUMB_PX_W: u32 = 144;
pub(super) const THUMB_PX_H: u32 = 80;
const THUMB_RGBA_BYTES: usize = (THUMB_PX_W as usize) * (THUMB_PX_H as usize) * 4;

const MAX_VISIBLE_SLOTS: usize = 48;
const MAX_CACHED_FRAMES: usize = 256;
const MAX_FAILED_TIMESTAMPS: usize = 256;
const VIEWPORT_DEBOUNCE: Duration = Duration::from_millis(80);
const METADATA_RECHECK_INTERVAL: Duration = Duration::from_secs(2);
const EXTRACT_TIMEOUT: Duration = Duration::from_secs(5);
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(15);

const LOD_STEPS_MS: &[u64] = &[
    100, 200, 500, 1_000, 2_000, 5_000, 10_000, 15_000, 30_000, 60_000, 120_000, 300_000, 600_000,
    1_200_000, 3_600_000,
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct SourceIdentity {
    pub media_path: String,
    pub file_len: u64,
    pub modified_nanos: u128,
    pub duration_ms: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum StripStatus {
    NoMedia { is_demo: bool },
    Unavailable(String),
    Active,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct ThumbnailSlot {
    pub start_ms: u64,
    pub end_ms: u64,
    pub sample_ms: u64,
    pub left_px: f32,
    pub width_px: f32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ViewportRequestKey {
    start_ms: u64,
    end_ms: u64,
    step_ms: u64,
    width_px: u32,
}

struct CachedFrame {
    pixels: Pixels,
    last_used: Cell<u64>,
}

#[derive(Clone)]
struct DecodeBatch {
    generation: u64,
    source: SourceIdentity,
    timestamps_ms: Vec<u64>,
    waker: Option<Waker>,
}

#[derive(Debug)]
enum DecodeResult {
    Frame {
        generation: u64,
        source: SourceIdentity,
        time_ms: u64,
        rgba: Arc<[u8]>,
    },
    Failed {
        generation: u64,
        source: SourceIdentity,
        time_ms: u64,
    },
    Unavailable {
        generation: u64,
        source: SourceIdentity,
        reason: String,
    },
}

#[derive(Debug)]
pub(crate) enum FrameOutcome {
    Frame(Arc<[u8]>),
    NoVideoTrack,
    MissingFfmpeg,
    Failed,
}

type FrameExtractor =
    Arc<dyn Fn(&str, u64, u64, &dyn Fn() -> bool) -> Option<FrameOutcome> + Send + Sync>;

struct ThumbnailWorker {
    latest_generation: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    tx: Option<Sender<DecodeBatch>>,
    rx: Receiver<DecodeResult>,
    handle: Option<JoinHandle<()>>,
}

impl ThumbnailWorker {
    fn spawn(extractor: FrameExtractor) -> Self {
        let latest_generation = Arc::new(AtomicU64::new(0));
        let shutdown = Arc::new(AtomicBool::new(false));
        let (req_tx, req_rx) = mpsc::channel::<DecodeBatch>();
        let (res_tx, res_rx) = mpsc::channel::<DecodeResult>();

        let gen_flag = latest_generation.clone();
        let stop_flag = shutdown.clone();
        let handle = thread::Builder::new()
            .name("cliptit-thumbnails".into())
            .spawn(move || {
                worker_loop(req_rx, res_tx, gen_flag, stop_flag, extractor);
            })
            .ok();

        Self {
            latest_generation,
            shutdown,
            tx: Some(req_tx),
            rx: res_rx,
            handle,
        }
    }

    fn cancel_in_flight(&self) -> u64 {
        self.latest_generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn submit(&self, mut batch: DecodeBatch) -> u64 {
        let generation = self.latest_generation.fetch_add(1, Ordering::AcqRel) + 1;
        batch.generation = generation;
        if let Some(tx) = &self.tx {
            let _ = tx.send(batch);
        }
        generation
    }

    fn try_recv(&self) -> Result<DecodeResult, TryRecvError> {
        self.rx.try_recv()
    }
}

impl Drop for ThumbnailWorker {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.latest_generation.fetch_add(1, Ordering::AcqRel);
        self.tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn worker_loop(
    req_rx: Receiver<DecodeBatch>,
    res_tx: Sender<DecodeResult>,
    latest_generation: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    extractor: FrameExtractor,
) {
    while let Ok(mut batch) = req_rx.recv() {
        // Drain queued stale batches so we always decode only the latest viewport.
        while let Ok(newer) = req_rx.try_recv() {
            batch = newer;
        }
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        let generation = batch.generation;
        if latest_generation.load(Ordering::Acquire) != generation {
            continue;
        }
        let cancelled = || {
            shutdown.load(Ordering::Acquire)
                || latest_generation.load(Ordering::Acquire) != generation
        };

        let mut extracted_any = false;
        let mut consecutive_failures = 0usize;
        for &time_ms in &batch.timestamps_ms {
            if cancelled() {
                break;
            }
            let Some(outcome) = extractor(
                &batch.source.media_path,
                time_ms,
                batch.source.duration_ms,
                &cancelled,
            ) else {
                break;
            };
            if cancelled() {
                break;
            }
            match outcome {
                FrameOutcome::Frame(rgba) => {
                    extracted_any = true;
                    consecutive_failures = 0;
                    if res_tx
                        .send(DecodeResult::Frame {
                            generation,
                            source: batch.source.clone(),
                            time_ms,
                            rgba,
                        })
                        .is_err()
                    {
                        return;
                    }
                    if let Some(waker) = &batch.waker {
                        waker();
                    }
                }
                FrameOutcome::MissingFfmpeg => {
                    let _ = res_tx.send(DecodeResult::Unavailable {
                        generation,
                        source: batch.source.clone(),
                        reason:
                            "FFmpeg is required for video thumbnails. Open Setup to install tools."
                                .into(),
                    });
                    if let Some(waker) = &batch.waker {
                        waker();
                    }
                    break;
                }
                FrameOutcome::NoVideoTrack => {
                    let _ = res_tx.send(DecodeResult::Unavailable {
                        generation,
                        source: batch.source.clone(),
                        reason: "This source has no decodable video stream for thumbnails.".into(),
                    });
                    if let Some(waker) = &batch.waker {
                        waker();
                    }
                    break;
                }
                FrameOutcome::Failed => {
                    consecutive_failures += 1;
                    let _ = res_tx.send(DecodeResult::Failed {
                        generation,
                        source: batch.source.clone(),
                        time_ms,
                    });
                    if let Some(waker) = &batch.waker {
                        waker();
                    }
                    // If the first three probes all fail without producing a single frame,
                    // stop hammering the decoder and surface an honest unavailable status.
                    if !extracted_any && consecutive_failures >= 3 {
                        let _ = res_tx.send(DecodeResult::Unavailable {
                            generation,
                            source: batch.source.clone(),
                            reason: "Video thumbnails could not be decoded from this media file."
                                .into(),
                        });
                        if let Some(waker) = &batch.waker {
                            waker();
                        }
                        break;
                    }
                }
            }
        }
    }
}

/// Plan source-aligned NLE thumbnail slots across half-open `[start_ms, end_ms)`.
///
/// Uses a quantized LOD step ladder aligned to `0 ms` so panning reuses cached tiles and
/// zooming shares timestamps across adjacent LOD levels. Always bounded to `<= MAX_VISIBLE_SLOTS`.
pub(super) fn plan_slots(
    duration_ms: u64,
    start_ms: u64,
    end_ms: u64,
    graph_w: f32,
) -> (u64, Vec<ThumbnailSlot>) {
    if duration_ms == 0 || start_ms >= end_ms || graph_w <= 1.0 {
        return (0, Vec::new());
    }
    let clamped_end = end_ms.min(duration_ms);
    if start_ms >= clamped_end {
        return (0, Vec::new());
    }
    let span_ms = end_ms - start_ms;
    let step_ms = select_lod_step_ms(span_ms, graph_w);
    if step_ms == 0 {
        return (0, Vec::new());
    }

    let first_idx = start_ms / step_ms;
    let last_idx = clamped_end.saturating_sub(1) / step_ms;
    let span_f = span_ms as f64;
    let width_f = graph_w as f64;

    let mut slots =
        Vec::with_capacity((last_idx - first_idx + 1).min(MAX_VISIBLE_SLOTS as u64) as usize);
    for idx in first_idx..=last_idx {
        if slots.len() >= MAX_VISIBLE_SLOTS {
            break;
        }
        let slot_start = idx.saturating_mul(step_ms);
        if slot_start >= duration_ms {
            break;
        }
        let slot_end = idx
            .saturating_add(1)
            .saturating_mul(step_ms)
            .min(duration_ms);
        if slot_end <= slot_start {
            continue;
        }
        let left_px = ((slot_start as f64 - start_ms as f64) / span_f * width_f) as f32;
        let right_px = ((slot_end as f64 - start_ms as f64) / span_f * width_f) as f32;
        let width_px = (right_px - left_px).max(1.0);
        let sample_ms = slot_start.min(duration_ms.saturating_sub(1));
        slots.push(ThumbnailSlot {
            start_ms: slot_start,
            end_ms: slot_end,
            sample_ms,
            left_px,
            width_px,
        });
    }
    (step_ms, slots)
}

fn select_lod_step_ms(span_ms: u64, graph_w: f32) -> u64 {
    let span_ms = span_ms.max(1);
    let raw_step = (span_ms as f64) * (TILE_TARGET_WIDTH as f64 / graph_w.max(1.0) as f64);
    // Reserve one slot for partial left/right edge alignment when grid does not divide start_ms.
    let cap_slots = (MAX_VISIBLE_SLOTS - 1).max(1) as u64;
    let min_step_for_cap = span_ms.div_ceil(cap_slots).max(1);
    let target = raw_step.max(min_step_for_cap as f64);

    for &step in LOD_STEPS_MS {
        if (step as f64) >= target * 0.85 && span_ms.div_ceil(step) < MAX_VISIBLE_SLOTS as u64 {
            return step;
        }
    }
    let coarse_unit = 600_000_u64;
    let multiples = ((target / coarse_unit as f64).ceil() as u64).max(1);
    multiples.saturating_mul(coarse_unit).max(min_step_for_cap)
}

/// Asynchronous local video thumbnail strip state owned per window inside `State`.
pub(crate) struct ThumbnailStrip {
    source_initialized: bool,
    source_project_id: String,
    source_path: Option<String>,
    source_duration_ms: u64,
    source_is_demo: bool,
    source_project_revision: u64,
    source: Option<SourceIdentity>,
    status: StripStatus,
    frames: HashMap<u64, CachedFrame>,
    failed: HashSet<u64>,
    protected_frames: HashSet<u64>,
    access_clock: Cell<u64>,
    visual_revision: u64,
    synced_visual_revision: u64,
    min_accepted_generation: u64,
    min_status_generation: u64,
    observed_graph_w: Cell<f32>,
    last_viewport: Option<ViewportRequestKey>,
    pending_dispatch: Option<(ViewportRequestKey, Instant)>,
    last_metadata_check: Option<Instant>,
    metadata_recheck_interval: Duration,
    worker: Option<ThumbnailWorker>,
    extractor: FrameExtractor,
    debounce: Duration,
    #[cfg(test)]
    metadata_check_count: usize,
}

impl ThumbnailStrip {
    pub(crate) fn new(snapshot: &Snapshot) -> Self {
        let mut strip = Self::with_extractor_and_recheck(
            Arc::new(default_ffmpeg_extractor),
            VIEWPORT_DEBOUNCE,
            METADATA_RECHECK_INTERVAL,
        );
        strip.reset_for_source(snapshot);
        strip.visual_revision = 0;
        strip.synced_visual_revision = 0;
        strip
    }

    fn with_extractor_and_recheck(
        extractor: FrameExtractor,
        debounce: Duration,
        metadata_recheck_interval: Duration,
    ) -> Self {
        Self {
            source_initialized: false,
            source_project_id: String::new(),
            source_path: None,
            source_duration_ms: 0,
            source_is_demo: false,
            source_project_revision: 0,
            source: None,
            status: StripStatus::NoMedia { is_demo: false },
            frames: HashMap::new(),
            failed: HashSet::new(),
            protected_frames: HashSet::new(),
            access_clock: Cell::new(0),
            visual_revision: 0,
            synced_visual_revision: 0,
            min_accepted_generation: 0,
            min_status_generation: 0,
            observed_graph_w: Cell::new(1320.0),
            last_viewport: None,
            pending_dispatch: None,
            last_metadata_check: None,
            metadata_recheck_interval,
            worker: None,
            extractor,
            debounce,
            #[cfg(test)]
            metadata_check_count: 0,
        }
    }

    #[cfg(test)]
    fn with_extractor(extractor: FrameExtractor, debounce: Duration) -> Self {
        Self::with_extractor_and_recheck(extractor, debounce, METADATA_RECHECK_INTERVAL)
    }

    /// Record the timeline graph width seen during view build.
    pub(super) fn observe_graph_width(&self, graph_w: f32) {
        if graph_w.is_finite() && graph_w >= 1.0 {
            self.observed_graph_w.set(graph_w);
        }
    }

    pub(super) fn status(&self) -> &StripStatus {
        &self.status
    }

    pub(super) fn visual_revision(&self) -> u64 {
        self.visual_revision
    }

    pub(super) fn is_loading(&self) -> bool {
        self.status == StripStatus::Active
            && (self.pending_dispatch.is_some()
                || (self.worker.is_some() && self.frames.is_empty() && self.failed.is_empty()))
    }

    /// Look up cached pixels for a planned slot and refresh its LRU recency.
    ///
    /// Returns the exact sample frame when decoded, or the nearest cached frame strictly inside
    /// the slot's own `[start_ms, end_ms)` source window (preserving source-time accuracy while
    /// zooming out). Never fabricates or reuses frames from outside the slot window.
    pub(super) fn pixels_for_slot(&self, slot: &ThumbnailSlot) -> Option<&Pixels> {
        let time_ms = self.resolve_slot_frame_time(slot)?;
        let entry = self.frames.get(&time_ms)?;
        entry.last_used.set(self.next_access_tick());
        Some(&entry.pixels)
    }

    fn resolve_slot_frame_time(&self, slot: &ThumbnailSlot) -> Option<u64> {
        if self.frames.contains_key(&slot.sample_ms) {
            return Some(slot.sample_ms);
        }
        // Fallback only to frames strictly inside this slot's own time window.
        let mut best: Option<(u64, u64)> = None;
        for &time_ms in self.frames.keys() {
            if time_ms >= slot.start_ms && time_ms < slot.end_ms {
                let dist = time_ms.abs_diff(slot.sample_ms);
                if best.is_none_or(|(best_dist, best_ts)| {
                    dist < best_dist || (dist == best_dist && time_ms < best_ts)
                }) {
                    best = Some((dist, time_ms));
                }
            }
        }
        best.map(|(_, time_ms)| time_ms)
    }

    fn next_access_tick(&self) -> u64 {
        let next = self.access_clock.get().wrapping_add(1);
        self.access_clock.set(next);
        next
    }

    fn update_visible_protection(&mut self, slots: &[ThumbnailSlot]) {
        self.protected_frames.clear();
        for slot in slots {
            self.protected_frames.insert(slot.sample_ms);
            if !self.frames.is_empty()
                && let Some(time_ms) = self.resolve_slot_frame_time(slot)
            {
                self.protected_frames.insert(time_ms);
                let tick = self.next_access_tick();
                if let Some(entry) = self.frames.get(&time_ms) {
                    entry.last_used.set(tick);
                }
            }
        }
    }

    /// Immediately clear cached frames and update status when source identity changes,
    /// without spawning worker threads. Rechecks file metadata on project revision changes
    /// or at a bounded cadence so same-path replacements invalidate stale pixels without
    /// hitting the filesystem on every animation frame.
    pub(crate) fn reset_if_source_changed(&mut self, snapshot: &Snapshot) -> bool {
        let descriptor_changed = !self.source_initialized
            || self.source_project_id != snapshot.project.id
            || self.source_path != snapshot.project.media_path
            || self.source_duration_ms != snapshot.project.duration_ms
            || self.source_is_demo != snapshot.project.is_demo;
        if descriptor_changed {
            return self.reset_for_source(snapshot);
        }

        let Some(path_str) = snapshot.project.media_path.as_deref() else {
            self.source_project_revision = snapshot.project_revision;
            return false;
        };
        if snapshot.project.duration_ms == 0 {
            self.source_project_revision = snapshot.project_revision;
            return false;
        }

        let now = Instant::now();
        let revision_changed = self.source_project_revision != snapshot.project_revision;
        let interval_elapsed = self.last_metadata_check.is_none_or(|last| {
            now.saturating_duration_since(last) >= self.metadata_recheck_interval
        });
        if !revision_changed && !interval_elapsed {
            return false;
        }

        self.source_project_revision = snapshot.project_revision;
        self.last_metadata_check = Some(now);
        let inspection = self.inspect_media_file_tracked(path_str);
        match (self.source.as_ref(), inspection) {
            (Some(current), Ok((file_len, modified_nanos)))
                if current.file_len == file_len && current.modified_nanos == modified_nanos =>
            {
                false
            }
            (None, Err(reason)) => {
                if matches!(&self.status, StripStatus::Unavailable(existing) if existing == &reason)
                {
                    false
                } else {
                    self.status = StripStatus::Unavailable(reason);
                    self.visual_revision = self.visual_revision.wrapping_add(1);
                    true
                }
            }
            (_, inspection) => self.apply_source_inspection(snapshot, path_str, inspection, now),
        }
    }

    /// Explicitly retry loading thumbnails for the current source after FFmpeg installation
    /// or media recovery, without requiring a project or path change.
    pub(crate) fn retry(&mut self, snapshot: &Snapshot, waker: Option<&Waker>) -> bool {
        self.reset_for_source(snapshot);
        self.sync(snapshot, waker)
    }

    /// Synchronize source identity, drain finished background frames, and schedule missing visible
    /// tiles without blocking the UI thread. Returns true when rendered visuals changed.
    pub(crate) fn sync(&mut self, snapshot: &Snapshot, waker: Option<&Waker>) -> bool {
        let mut changed = self.reset_if_source_changed(snapshot);

        let planned = if self.status == StripStatus::Active && self.source.is_some() {
            let graph_w = self.observed_graph_w.get().max(1.0);
            let start_ms = snapshot.timeline.start_ms;
            let end_ms = snapshot.timeline.end_ms.max(start_ms + 1);
            let (step_ms, slots) =
                plan_slots(snapshot.project.duration_ms, start_ms, end_ms, graph_w);
            self.update_visible_protection(&slots);
            let viewport_key = ViewportRequestKey {
                start_ms,
                end_ms,
                step_ms,
                width_px: graph_w.round() as u32,
            };
            let viewport_changed = self.last_viewport != Some(viewport_key);
            let first_for_source = self.last_viewport.is_none();
            if !slots.is_empty() && viewport_changed && !first_for_source {
                // Cancel stale viewport work and fence its Failed/Unavailable results
                // before draining so old terminal errors cannot abort the new viewport.
                self.cancel_viewport_work();
            }
            Some((viewport_key, viewport_changed, first_for_source, slots))
        } else {
            self.protected_frames.clear();
            None
        };

        changed |= self.drain_worker();

        if self.status != StripStatus::Active {
            self.protected_frames.clear();
            return self.finish_sync(changed);
        }
        let Some(source) = self.source.clone() else {
            return self.finish_sync(changed);
        };
        let Some((viewport_key, viewport_changed, first_for_source, slots)) = planned else {
            return self.finish_sync(changed);
        };
        if slots.is_empty() {
            return self.finish_sync(changed);
        }
        if changed {
            self.update_visible_protection(&slots);
        }

        if viewport_changed {
            self.last_viewport = Some(viewport_key);
            if first_for_source || self.debounce.is_zero() {
                self.pending_dispatch = None;
                self.dispatch_missing(&source, &slots, waker);
            } else {
                // Keep stale zoom/pan decode work cancelled and debounce the new spawn.
                self.pending_dispatch = Some((viewport_key, Instant::now() + self.debounce));
            }
        } else if let Some((pending_key, deadline)) = self.pending_dispatch
            && pending_key == viewport_key
            && Instant::now() >= deadline
        {
            self.pending_dispatch = None;
            self.dispatch_missing(&source, &slots, waker);
        }

        self.finish_sync(changed)
    }

    fn finish_sync(&mut self, changed: bool) -> bool {
        let visual_changed = self.synced_visual_revision != self.visual_revision;
        self.synced_visual_revision = self.visual_revision;
        changed || visual_changed
    }

    /// Suggested poll wake interval while thumbnails are debouncing or decoding.
    pub(crate) fn wake_interval(&self) -> Option<Duration> {
        if let Some((_, deadline)) = self.pending_dispatch {
            let remaining = deadline.saturating_duration_since(Instant::now());
            return Some(remaining.max(Duration::from_millis(16)));
        }
        None
    }

    /// Stop the background extractor and join its worker thread immediately on shutdown.
    pub(crate) fn shutdown(&mut self) {
        self.pending_dispatch = None;
        self.worker = None;
        self.min_accepted_generation = 0;
        self.min_status_generation = 0;
    }

    fn inspect_media_file_tracked(&mut self, path_str: &str) -> Result<(u64, u128), String> {
        #[cfg(test)]
        {
            self.metadata_check_count += 1;
        }
        inspect_media_file(path_str)
    }

    fn cancel_viewport_work(&mut self) {
        if let Some(worker) = &self.worker {
            let fence = worker.cancel_in_flight();
            self.min_status_generation = self.min_status_generation.max(fence);
        }
    }

    fn clear_cache_and_cancel_in_flight(&mut self) {
        self.last_viewport = None;
        self.pending_dispatch = None;
        self.frames.clear();
        self.failed.clear();
        self.protected_frames.clear();
        self.access_clock.set(0);

        if let Some(worker) = &self.worker {
            let fence = worker.cancel_in_flight();
            self.min_accepted_generation = fence;
            self.min_status_generation = fence;
        }
    }

    fn reset_for_source(&mut self, snapshot: &Snapshot) -> bool {
        self.source_initialized = true;
        self.source_project_id = snapshot.project.id.clone();
        self.source_path = snapshot.project.media_path.clone();
        self.source_duration_ms = snapshot.project.duration_ms;
        self.source_is_demo = snapshot.project.is_demo;
        self.source_project_revision = snapshot.project_revision;
        self.clear_cache_and_cancel_in_flight();

        let Some(path_str) = snapshot.project.media_path.as_deref() else {
            self.last_metadata_check = None;
            self.source = None;
            self.status = StripStatus::NoMedia {
                is_demo: snapshot.project.is_demo,
            };
            self.visual_revision = self.visual_revision.wrapping_add(1);
            return true;
        };

        if snapshot.project.duration_ms == 0 {
            self.last_metadata_check = None;
            self.source = None;
            self.status = StripStatus::Unavailable("Media duration is zero.".into());
            self.visual_revision = self.visual_revision.wrapping_add(1);
            return true;
        }

        let now = Instant::now();
        let inspection = self.inspect_media_file_tracked(path_str);
        self.apply_source_inspection(snapshot, path_str, inspection, now)
    }

    fn apply_source_inspection(
        &mut self,
        snapshot: &Snapshot,
        path_str: &str,
        inspection: Result<(u64, u128), String>,
        checked_at: Instant,
    ) -> bool {
        self.source_initialized = true;
        self.source_project_id = snapshot.project.id.clone();
        self.source_path = snapshot.project.media_path.clone();
        self.source_duration_ms = snapshot.project.duration_ms;
        self.source_is_demo = snapshot.project.is_demo;
        self.source_project_revision = snapshot.project_revision;
        self.last_metadata_check = Some(checked_at);
        self.clear_cache_and_cancel_in_flight();

        match inspection {
            Ok((file_len, modified_nanos)) => {
                self.source = Some(SourceIdentity {
                    media_path: path_str.to_string(),
                    file_len,
                    modified_nanos,
                    duration_ms: snapshot.project.duration_ms,
                });
                self.status = StripStatus::Active;
            }
            Err(reason) => {
                self.source = None;
                self.status = StripStatus::Unavailable(reason);
            }
        }
        self.visual_revision = self.visual_revision.wrapping_add(1);
        true
    }

    fn dispatch_missing(
        &mut self,
        source: &SourceIdentity,
        slots: &[ThumbnailSlot],
        waker: Option<&Waker>,
    ) {
        let mut missing: Vec<u64> = Vec::new();
        let mut seen = HashSet::new();
        for slot in slots {
            let ts = slot.sample_ms;
            if seen.insert(ts) && !self.frames.contains_key(&ts) && !self.failed.contains(&ts) {
                missing.push(ts);
            }
        }
        if missing.is_empty() {
            self.cancel_viewport_work();
            return;
        }
        let worker = self
            .worker
            .get_or_insert_with(|| ThumbnailWorker::spawn(self.extractor.clone()));
        let generation = worker.submit(DecodeBatch {
            generation: 0,
            source: source.clone(),
            timestamps_ms: missing,
            waker: waker.cloned(),
        });
        self.min_status_generation = self.min_status_generation.max(generation);
    }

    fn drain_worker(&mut self) -> bool {
        let Some(worker) = &self.worker else {
            return false;
        };
        let mut results = Vec::new();
        while let Ok(item) = worker.try_recv() {
            results.push(item);
        }
        if results.is_empty() {
            return false;
        }
        let mut changed = false;
        for result in results {
            changed |= self.apply_decode_result(result);
        }
        changed
    }

    fn apply_decode_result(&mut self, result: DecodeResult) -> bool {
        let min_status_generation = self.min_accepted_generation.max(self.min_status_generation);
        match result {
            DecodeResult::Frame {
                generation,
                source,
                time_ms,
                rgba,
            } => {
                if generation < self.min_accepted_generation
                    || self.source.as_ref() != Some(&source)
                {
                    return false;
                }
                if rgba.len() != THUMB_RGBA_BYTES {
                    return false;
                }
                let pixels = Pixels::from_shared(THUMB_PX_W, THUMB_PX_H, rgba);
                self.insert_frame(time_ms, pixels);
                true
            }
            DecodeResult::Failed {
                generation,
                source,
                time_ms,
            } => {
                if generation < min_status_generation || self.source.as_ref() != Some(&source) {
                    return false;
                }
                if self.failed.len() < MAX_FAILED_TIMESTAMPS {
                    self.failed.insert(time_ms);
                }
                false
            }
            DecodeResult::Unavailable {
                generation,
                source,
                reason,
            } => {
                if generation < min_status_generation || self.source.as_ref() != Some(&source) {
                    return false;
                }
                if self.frames.is_empty() {
                    self.status = StripStatus::Unavailable(reason);
                    self.visual_revision = self.visual_revision.wrapping_add(1);
                    return true;
                }
                false
            }
        }
    }

    fn insert_frame(&mut self, time_ms: u64, pixels: Pixels) {
        let clock = self.next_access_tick();
        if !self.frames.contains_key(&time_ms) && self.frames.len() >= MAX_CACHED_FRAMES {
            let evict_ts = self
                .frames
                .iter()
                .filter(|(ts, _)| !self.protected_frames.contains(ts))
                .min_by_key(|(_, entry)| entry.last_used.get())
                .or_else(|| {
                    self.frames
                        .iter()
                        .min_by_key(|(_, entry)| entry.last_used.get())
                })
                .map(|(&ts, _)| ts);
            if let Some(oldest_ts) = evict_ts {
                self.frames.remove(&oldest_ts);
            }
        }
        self.frames.insert(
            time_ms,
            CachedFrame {
                pixels,
                last_used: Cell::new(clock),
            },
        );
        self.visual_revision = self.visual_revision.wrapping_add(1);
    }

    #[cfg(test)]
    pub(crate) fn cached_frame_count(&self) -> usize {
        self.frames.len()
    }

    #[cfg(test)]
    pub(crate) fn inject_test_frame(&mut self, time_ms: u64, rgba: Vec<u8>) {
        self.status = StripStatus::Active;
        let pixels = Pixels::from_rgba(THUMB_PX_W, THUMB_PX_H, rgba);
        self.insert_frame(time_ms, pixels);
    }

    #[cfg(test)]
    pub(crate) fn set_test_unavailable(&mut self, reason: impl Into<String>) {
        self.status = StripStatus::Unavailable(reason.into());
        self.visual_revision = self.visual_revision.wrapping_add(1);
    }

    #[cfg(test)]
    pub(crate) fn set_test_extractor(&mut self, extractor: FrameExtractor, debounce: Duration) {
        self.shutdown();
        self.extractor = extractor;
        self.debounce = debounce;
    }
}

fn inspect_media_file(path_str: &str) -> Result<(u64, u128), String> {
    let path = Path::new(path_str);
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or(path_str);
    match std::fs::metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err(format!(
            "Video thumbnails unavailable: {name} was not found."
        )),
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => Err(format!(
            "Video thumbnails unavailable: permission denied reading {name}."
        )),
        Err(err) => Err(format!(
            "Video thumbnails unavailable: could not access {name} ({err})."
        )),
        Ok(meta) if !meta.is_file() => Err(format!(
            "Video thumbnails unavailable: {name} is not a regular media file."
        )),
        Ok(meta) if meta.len() == 0 => Err(format!(
            "Video thumbnails unavailable: {name} is empty (0 bytes)."
        )),
        Ok(meta) => {
            let modified_nanos = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|dur| dur.as_nanos())
                .unwrap_or(0);
            Ok((meta.len(), modified_nanos))
        }
    }
}

/// Locate FFmpeg in PATH plus standard package-manager locations for macOS/Linux/Windows GUI launches.
fn find_ffmpeg() -> Option<PathBuf> {
    let binary = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).collect())
        .unwrap_or_default();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        dirs.push(home.join(".local/bin"));
        dirs.push(home.join(".cargo/bin"));
    }
    #[cfg(not(windows))]
    {
        for extra in [
            "/opt/homebrew/bin",
            "/usr/local/bin",
            "/home/linuxbrew/.linuxbrew/bin",
        ] {
            dirs.push(PathBuf::from(extra));
        }
    }
    for dir in dirs {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn default_ffmpeg_extractor(
    media_path: &str,
    time_ms: u64,
    duration_ms: u64,
    cancelled: &dyn Fn() -> bool,
) -> Option<FrameOutcome> {
    let Some(ffmpeg) = find_ffmpeg() else {
        return Some(FrameOutcome::MissingFfmpeg);
    };
    let clamped_ms = time_ms.min(duration_ms.saturating_sub(1));
    match run_ffmpeg_frame(&ffmpeg, media_path, clamped_ms, cancelled)? {
        FrameOutcome::Frame(rgba) => Some(FrameOutcome::Frame(rgba)),
        FrameOutcome::NoVideoTrack => Some(FrameOutcome::NoVideoTrack),
        FrameOutcome::MissingFfmpeg => Some(FrameOutcome::MissingFfmpeg),
        FrameOutcome::Failed if clamped_ms > 0 => {
            // Near EOF or inside a trailing audio-only tail, step back 1s once before giving up.
            let fallback_ms = clamped_ms.saturating_sub(1_000);
            run_ffmpeg_frame(&ffmpeg, media_path, fallback_ms, cancelled)
        }
        FrameOutcome::Failed => Some(FrameOutcome::Failed),
    }
}

fn run_ffmpeg_frame(
    ffmpeg: &Path,
    media_path: &str,
    time_ms: u64,
    cancelled: &dyn Fn() -> bool,
) -> Option<FrameOutcome> {
    run_ffmpeg_frame_with_timeout(ffmpeg, media_path, time_ms, EXTRACT_TIMEOUT, cancelled)
}

fn run_ffmpeg_frame_with_timeout(
    ffmpeg: &Path,
    media_path: &str,
    time_ms: u64,
    timeout: Duration,
    cancelled: &dyn Fn() -> bool,
) -> Option<FrameOutcome> {
    if cancelled() {
        return None;
    }
    let seek_arg = format!("{:.3}", time_ms as f64 / 1_000.0);
    let filter_arg = format!(
        "scale={THUMB_PX_W}:{THUMB_PX_H}:force_original_aspect_ratio=increase,crop={THUMB_PX_W}:{THUMB_PX_H}"
    );
    let args: [OsString; 19] = [
        OsString::from("-hide_banner"),
        OsString::from("-loglevel"),
        OsString::from("error"),
        OsString::from("-nostdin"),
        OsString::from("-ss"),
        OsString::from(seek_arg),
        OsString::from("-i"),
        OsString::from(media_path),
        OsString::from("-an"),
        OsString::from("-sn"),
        OsString::from("-dn"),
        OsString::from("-frames:v"),
        OsString::from("1"),
        OsString::from("-vf"),
        OsString::from(filter_arg),
        OsString::from("-f"),
        OsString::from("rawvideo"),
        OsString::from("-pix_fmt"),
        OsString::from("rgba"),
    ];

    let mut command = Command::new(ffmpeg);
    command.args(args).arg("pipe:1");

    match run_bounded_command(
        command,
        timeout,
        CANCEL_POLL_INTERVAL,
        THUMB_RGBA_BYTES + 1,
        8 * 1024,
        cancelled,
    ) {
        BoundedCommandOutcome::Cancelled => None,
        BoundedCommandOutcome::TimedOut => Some(FrameOutcome::Failed),
        BoundedCommandOutcome::SpawnError(err) if err.kind() == std::io::ErrorKind::NotFound => {
            Some(FrameOutcome::MissingFfmpeg)
        }
        BoundedCommandOutcome::SpawnError(_) => Some(FrameOutcome::Failed),
        BoundedCommandOutcome::Completed {
            status,
            stdout,
            stderr,
        } => {
            if cancelled() {
                return None;
            }
            if stdout.len() == THUMB_RGBA_BYTES {
                return Some(FrameOutcome::Frame(Arc::from(stdout)));
            }

            let stderr_text = String::from_utf8_lossy(&stderr).to_ascii_lowercase();
            if stderr_text.contains("does not contain any stream")
                || stderr_text.contains("matches no streams")
                || stderr_text.contains("no video")
            {
                return Some(FrameOutcome::NoVideoTrack);
            }

            if status.success() && stdout.is_empty() && time_ms == 0 {
                return Some(FrameOutcome::NoVideoTrack);
            }

            Some(FrameOutcome::Failed)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cliptit_core::{Engine, Project};
    use std::sync::atomic::AtomicUsize;

    fn solid_rgba(r: u8, g: u8, b: u8) -> Arc<[u8]> {
        let mut buf = vec![0u8; THUMB_RGBA_BYTES];
        for px in buf.as_chunks_mut::<4>().0 {
            px[0] = r;
            px[1] = g;
            px[2] = b;
            px[3] = 255;
        }
        Arc::from(buf)
    }

    #[test]
    fn plan_slots_bounds_density_and_aligns_to_source_grid() {
        // 4-hour VOD at 1320px width.
        let (step_4h, slots_4h) = plan_slots(14_400_000, 0, 14_400_000, 1320.0);
        assert!(step_4h > 0);
        assert!(!slots_4h.is_empty());
        assert!(slots_4h.len() <= MAX_VISIBLE_SLOTS);
        for slot in &slots_4h {
            assert_eq!(slot.start_ms % step_4h, 0);
            assert_eq!(slot.sample_ms, slot.start_ms);
            assert!(slot.end_ms <= 14_400_000);
            assert!(slot.width_px >= 1.0);
        }

        // Narrow 30s zoom on 4-hour VOD produces fine aligned slots with accurate positions.
        let (step_30s, slots_30s) = plan_slots(14_400_000, 7_200_500, 7_230_500, 1320.0);
        assert!(step_30s < step_4h);
        assert!(slots_30s.len() <= MAX_VISIBLE_SLOTS);
        assert!(slots_30s.first().unwrap().start_ms <= 7_200_500);
        assert!(slots_30s.last().unwrap().end_ms >= 7_230_500);
        // Panning by 200ms within the same grid keeps identical sample timestamps.
        let (step_pan, slots_pan) = plan_slots(14_400_000, 7_200_700, 7_230_700, 1320.0);
        assert_eq!(step_pan, step_30s);
        let ts_a: Vec<u64> = slots_30s.iter().map(|s| s.sample_ms).collect();
        let ts_b: Vec<u64> = slots_pan.iter().map(|s| s.sample_ms).collect();
        assert_eq!(
            ts_a, ts_b,
            "small pan should reuse identical grid timestamps"
        );
    }

    #[test]
    fn strip_handles_missing_media_async_decode_lru_bound_and_stale_source_protection() {
        let dir = std::env::temp_dir().join(format!(
            "cliptit-thumb-unit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file_a = dir.join("source_a.mp4");
        let file_b = dir.join("source_b.mp4");
        std::fs::write(&file_a, b"dummy-a").unwrap();
        std::fs::write(&file_b, b"dummy-b-longer").unwrap();

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let extractor: FrameExtractor = Arc::new(move |path, time_ms, _dur, cancelled| {
            if cancelled() {
                return None;
            }
            calls_ref.fetch_add(1, Ordering::Relaxed);
            let tag = if path.ends_with("source_a.mp4") {
                40
            } else {
                200
            };
            let green = ((time_ms / 1_000) % 255) as u8;
            Some(FrameOutcome::Frame(solid_rgba(tag, green, 120)))
        });

        let mut strip = ThumbnailStrip::with_extractor(extractor, Duration::ZERO);
        strip.observe_graph_width(720.0);

        // 1. Demo / no-media project stays cleanly in NoMedia and never invokes extractor.
        let demo_snap = Engine::demo().snapshot();
        assert!(strip.sync(&demo_snap, None));
        assert_eq!(strip.status(), &StripStatus::NoMedia { is_demo: true });
        assert_eq!(calls.load(Ordering::Relaxed), 0);

        // 2. Real media path triggers async decode and populates frames.
        let project_a = Project {
            id: "proj-a".into(),
            duration_ms: 60_000,
            media_path: Some(file_a.to_string_lossy().into_owned()),
            ..Project::default()
        };
        let snap_a = Engine::new(project_a).snapshot();
        strip.sync(&snap_a, None);
        assert_eq!(strip.status(), &StripStatus::Active);

        let deadline = Instant::now() + Duration::from_secs(3);
        let (_, slots_a) = plan_slots(60_000, 0, 60_000, 720.0);
        while strip.cached_frame_count() < slots_a.len() {
            assert!(
                Instant::now() < deadline,
                "thumbnails did not finish decoding"
            );
            strip.sync(&snap_a, None);
            thread::sleep(Duration::from_millis(10));
        }
        assert!(strip.pixels_for_slot(&slots_a[0]).is_some());

        // 3. Switching to source B clears source A cache and rejects any stale frames.
        let project_b = Project {
            id: "proj-b".into(),
            duration_ms: 120_000,
            media_path: Some(file_b.to_string_lossy().into_owned()),
            ..Project::default()
        };
        let snap_b = Engine::new(project_b).snapshot();
        assert!(strip.sync(&snap_b, None));
        assert_eq!(strip.cached_frame_count(), 0);
        let (_, slots_b) = plan_slots(120_000, 0, 120_000, 720.0);
        let deadline = Instant::now() + Duration::from_secs(3);
        while strip.cached_frame_count() < slots_b.len() {
            assert!(
                Instant::now() < deadline,
                "source B thumbnails did not finish"
            );
            strip.sync(&snap_b, None);
            thread::sleep(Duration::from_millis(10));
        }

        // 4. LRU cap enforces MAX_CACHED_FRAMES bound.
        for i in 0..(MAX_CACHED_FRAMES as u64 + 40) {
            strip.insert_frame(
                10_000_000 + i * 1_000,
                Pixels::from_shared(THUMB_PX_W, THUMB_PX_H, solid_rgba(1, 2, 3)),
            );
        }
        assert!(strip.cached_frame_count() <= MAX_CACHED_FRAMES);

        // 5. Missing file surfaces clear unavailable message and never fakes frames.
        let missing_project = Project {
            id: "proj-missing".into(),
            duration_ms: 30_000,
            media_path: Some(
                dir.join("does_not_exist.mp4")
                    .to_string_lossy()
                    .into_owned(),
            ),
            ..Project::default()
        };
        let snap_missing = Engine::new(missing_project).snapshot();
        assert!(strip.sync(&snap_missing, None));
        match strip.status() {
            StripStatus::Unavailable(msg) => assert!(msg.contains("not found"), "msg={msg}"),
            other => panic!("expected Unavailable, got {other:?}"),
        }
        assert_eq!(strip.cached_frame_count(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_zoom_cancels_in_flight_batch_and_decodes_latest_viewport() {
        let dir = std::env::temp_dir().join(format!(
            "cliptit-thumb-zoom-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("long.mp4");
        std::fs::write(&file, b"dummy-long-video").unwrap();

        let (started_tx, started_rx) = mpsc::channel::<u64>();
        let gate_cancelled = Arc::new(AtomicBool::new(false));
        let gate_cancelled_ref = gate_cancelled.clone();
        let extractor: FrameExtractor = Arc::new(move |_path, time_ms, _dur, cancelled| {
            if time_ms == 0 {
                let _ = started_tx.send(time_ms);
                // Block first frame until cancelled by a newer zoom viewport.
                let deadline = Instant::now() + Duration::from_secs(2);
                while !cancelled() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(5));
                }
                if cancelled() {
                    gate_cancelled_ref.store(true, Ordering::Release);
                    return None;
                }
            }
            if cancelled() {
                return None;
            }
            Some(FrameOutcome::Frame(solid_rgba(90, 140, 200)))
        });

        let engine = Engine::new(Project {
            id: "zoom-proj".into(),
            duration_ms: 600_000,
            media_path: Some(file.to_string_lossy().into_owned()),
            ..Project::default()
        });
        let mut strip = ThumbnailStrip::with_extractor(extractor, Duration::ZERO);
        strip.observe_graph_width(720.0);

        let initial_snap = engine.snapshot();
        strip.sync(&initial_snap, None);
        assert_eq!(started_rx.recv_timeout(Duration::from_secs(2)).unwrap(), 0);

        // Zoom to [300s, 330s) while the initial batch is still decoding t=0.
        engine
            .execute_json(serde_json::json!({
                "command": "set_zoom",
                "start_ms": 300_000,
                "end_ms": 330_000
            }))
            .unwrap();
        let zoomed_snap = engine.snapshot();
        strip.sync(&zoomed_snap, None);

        let (_, zoomed_slots) = plan_slots(600_000, 300_000, 330_000, 720.0);
        let deadline = Instant::now() + Duration::from_secs(3);
        while strip.pixels_for_slot(&zoomed_slots[0]).is_none() {
            assert!(
                Instant::now() < deadline,
                "zoomed viewport slots did not decode"
            );
            strip.sync(&zoomed_snap, None);
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            gate_cancelled.load(Ordering::Acquire),
            "stale initial batch must be cancelled on zoom"
        );
        // Frame 0 from the cancelled full-range batch must never have been inserted.
        assert!(!strip.frames.contains_key(&0));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn real_ffmpeg_extracts_distinct_video_frames_when_installed() {
        let Some(ffmpeg) = find_ffmpeg() else {
            return;
        };
        let dir = std::env::temp_dir().join(format!(
            "cliptit-thumb-ffmpeg-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mp4 = dir.join("clip.mp4");
        // Generate a tiny 2-second test video with changing frame color/pattern via lavfi.
        let status = Command::new(&ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=2:size=160x90:rate=10",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&mp4)
            .status()
            .expect("spawn ffmpeg testsrc");
        if !status.success() {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }

        let path = mp4.to_string_lossy().into_owned();
        let f0 = default_ffmpeg_extractor(&path, 0, 2_000, &|| false).expect("frame 0");
        let f1 = default_ffmpeg_extractor(&path, 1_500, 2_000, &|| false).expect("frame 1");
        match (f0, f1) {
            (FrameOutcome::Frame(a), FrameOutcome::Frame(b)) => {
                assert_eq!(a.len(), THUMB_RGBA_BYTES);
                assert_eq!(b.len(), THUMB_RGBA_BYTES);
                assert_ne!(a, b, "frames at 0ms and 1500ms should differ");
            }
            (a, b) => panic!("expected two decoded frames, got {a:?} and {b:?}"),
        }

        // Audio-only file must report NoVideoTrack instead of faking images.
        let wav = dir.join("audio_only.wav");
        let audio_ok = Command::new(&ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=1",
            ])
            .arg(&wav)
            .status()
            .is_ok_and(|s| s.success());
        if audio_ok {
            let outcome = default_ffmpeg_extractor(&wav.to_string_lossy(), 0, 1_000, &|| false)
                .expect("audio outcome");
            assert!(
                matches!(outcome, FrameOutcome::NoVideoTrack | FrameOutcome::Failed),
                "audio-only source must not produce video frame: {outcome:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn first_pixel_rgba(pixels: &Pixels) -> [u8; 4] {
        pixels
            .with_rgba(|_, _, bytes| [bytes[0], bytes[1], bytes[2], bytes[3]])
            .expect("pixels should expose rgba bytes")
    }

    #[test]
    fn cache_eviction_protects_visible_slots_and_refreshes_lru_without_churn() {
        let dir = std::env::temp_dir().join(format!(
            "cliptit-thumb-evict-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("evict.mp4");
        std::fs::write(&file, b"eviction-regression-media").unwrap();

        let requested = Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
        let requested_ref = requested.clone();
        let extractor: FrameExtractor = Arc::new(move |_path, time_ms, _dur, cancelled| {
            if cancelled() {
                return None;
            }
            requested_ref.lock().unwrap().push(time_ms);
            let r = ((time_ms / 1_000) % 250) as u8;
            Some(FrameOutcome::Frame(solid_rgba(r, 110, 190)))
        });

        let engine = Engine::new(Project {
            id: "evict-proj".into(),
            duration_ms: 600_000,
            media_path: Some(file.to_string_lossy().into_owned()),
            ..Project::default()
        });
        engine
            .execute_json(serde_json::json!({
                "command": "set_zoom",
                "start_ms": 0,
                "end_ms": 60_000
            }))
            .unwrap();

        let mut strip = ThumbnailStrip::with_extractor(extractor, Duration::ZERO);
        strip.observe_graph_width(1320.0);

        // 1. Decode viewport A ([0, 60s)) so all its slots enter the cache first.
        let snap_a = engine.snapshot();
        let (_, slots_a) = plan_slots(600_000, 0, 60_000, 1320.0);
        assert!(slots_a.len() >= 8, "expected multiple visible slots");
        strip.sync(&snap_a, None);
        let deadline = Instant::now() + Duration::from_secs(3);
        while slots_a.iter().any(|s| strip.pixels_for_slot(s).is_none()) {
            assert!(Instant::now() < deadline, "viewport A did not finish");
            strip.sync(&snap_a, None);
            thread::sleep(Duration::from_millis(10));
        }

        // 2. Pan away to viewport B so viewport A is no longer protected, then fill the
        //    cache to MAX_CACHED_FRAMES (256) such that half of viewport A's slots survive
        //    as the OLDEST entries in the cache while the other half are evicted.
        engine
            .execute_json(serde_json::json!({
                "command": "set_zoom",
                "start_ms": 300_000,
                "end_ms": 360_000
            }))
            .unwrap();
        let snap_b = engine.snapshot();
        let (_, slots_b) = plan_slots(600_000, 300_000, 360_000, 1320.0);
        strip.sync(&snap_b, None);
        let deadline = Instant::now() + Duration::from_secs(3);
        while slots_b.iter().any(|s| strip.pixels_for_slot(s).is_none()) {
            assert!(Instant::now() < deadline, "viewport B did not finish");
            strip.sync(&snap_b, None);
            thread::sleep(Duration::from_millis(10));
        }

        // Rebuild cache contents to exact capacity (256): keep the first half of viewport A's
        // sample timestamps with the lowest last_used ticks, drop the second half, and fill
        // the rest with newer non-visible frames.
        let keep_count = slots_a.len() / 2;
        let reused_ts: Vec<u64> = slots_a[..keep_count].iter().map(|s| s.sample_ms).collect();
        let missing_ts: Vec<u64> = slots_a[keep_count..].iter().map(|s| s.sample_ms).collect();
        strip.frames.clear();
        strip.protected_frames.clear();
        strip.access_clock.set(0);
        for &ts in &reused_ts {
            strip.insert_frame(
                ts,
                Pixels::from_shared(THUMB_PX_W, THUMB_PX_H, solid_rgba(42, 42, 42)),
            );
        }
        let filler_count = MAX_CACHED_FRAMES - reused_ts.len();
        for i in 0..filler_count {
            strip.insert_frame(
                1_000_000 + (i as u64) * 100,
                Pixels::from_shared(THUMB_PX_W, THUMB_PX_H, solid_rgba(9, 9, 9)),
            );
        }
        assert_eq!(strip.cached_frame_count(), MAX_CACHED_FRAMES);
        for &ts in &reused_ts {
            assert!(strip.frames.contains_key(&ts));
        }
        for &ts in &missing_ts {
            assert!(!strip.frames.contains_key(&ts));
        }

        // 3. Pan/zoom back to viewport A. Reused older entries must NOT be evicted as the
        //    missing slots decode into the full 256-frame cache, and reused entries must not
        //    be re-requested from the worker.
        requested.lock().unwrap().clear();
        strip.sync(&snap_a, None);
        let deadline = Instant::now() + Duration::from_secs(3);
        while slots_a.iter().any(|s| strip.pixels_for_slot(s).is_none()) {
            assert!(
                Instant::now() < deadline,
                "viewport A left blank slots after cache eviction"
            );
            strip.sync(&snap_a, None);
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(strip.cached_frame_count(), MAX_CACHED_FRAMES);
        for slot in &slots_a {
            assert!(
                strip.pixels_for_slot(slot).is_some(),
                "visible slot at {}ms became blank",
                slot.sample_ms
            );
        }
        let decoded_calls = requested.lock().unwrap().clone();
        assert_eq!(
            decoded_calls.len(),
            missing_ts.len(),
            "worker should decode only the missing slots without churn: {decoded_calls:?}"
        );
        for &ts in &reused_ts {
            assert!(
                !decoded_calls.contains(&ts),
                "reused cached slot {ts}ms must not be re-decoded"
            );
        }

        // 4. Additional non-visible inserts while viewport A stays visible keep all visible
        //    slots intact and maintain the MAX_CACHED_FRAMES memory cap.
        for i in 0..64u64 {
            strip.insert_frame(
                2_000_000 + i * 100,
                Pixels::from_shared(THUMB_PX_W, THUMB_PX_H, solid_rgba(7, 8, 9)),
            );
        }
        assert_eq!(strip.cached_frame_count(), MAX_CACHED_FRAMES);
        for slot in &slots_a {
            assert!(
                strip.pixels_for_slot(slot).is_some(),
                "visible slot at {}ms was evicted by new inserts",
                slot.sample_ms
            );
        }

        // 5. pixels_for_slot refreshes LRU recency even when protected_frames is empty.
        strip.protected_frames.clear();
        let oldest_slot = &slots_a[0];
        let oldest_ts = oldest_slot.sample_ms;
        // Force oldest_ts to have the smallest last_used before reading it.
        strip.frames.get(&oldest_ts).unwrap().last_used.set(0);
        assert!(strip.pixels_for_slot(oldest_slot).is_some());
        for i in 0..10u64 {
            strip.insert_frame(
                3_000_000 + i * 100,
                Pixels::from_shared(THUMB_PX_W, THUMB_PX_H, solid_rgba(3, 4, 5)),
            );
        }
        assert_eq!(strip.cached_frame_count(), MAX_CACHED_FRAMES);
        assert!(
            strip.frames.contains_key(&oldest_ts),
            "pixels_for_slot must refresh LRU recency so recently displayed frames survive eviction"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn retry_recovers_after_missing_ffmpeg_and_restored_media_without_changing_source() {
        let dir = std::env::temp_dir().join(format!(
            "cliptit-thumb-retry-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("clip.mp4");
        std::fs::write(&file, b"ffmpeg-retry-media").unwrap();

        // Subcase A: MissingFfmpeg -> Unavailable -> FFmpeg becomes available -> retry -> Active.
        let ffmpeg_installed = Arc::new(AtomicBool::new(false));
        let ffmpeg_flag = ffmpeg_installed.clone();
        let extractor: FrameExtractor = Arc::new(move |_path, _time_ms, _dur, cancelled| {
            if cancelled() {
                return None;
            }
            if !ffmpeg_flag.load(Ordering::Acquire) {
                return Some(FrameOutcome::MissingFfmpeg);
            }
            Some(FrameOutcome::Frame(solid_rgba(30, 180, 90)))
        });

        let snap = Engine::new(Project {
            id: "retry-ffmpeg".into(),
            duration_ms: 60_000,
            media_path: Some(file.to_string_lossy().into_owned()),
            ..Project::default()
        })
        .snapshot();
        let (_, slots) = plan_slots(60_000, 0, 60_000, 720.0);

        let mut strip = ThumbnailStrip::with_extractor(extractor.clone(), Duration::ZERO);
        strip.observe_graph_width(720.0);
        strip.sync(&snap, None);

        let deadline = Instant::now() + Duration::from_secs(3);
        while !matches!(strip.status(), StripStatus::Unavailable(_)) {
            assert!(
                Instant::now() < deadline,
                "expected MissingFfmpeg unavailable"
            );
            strip.sync(&snap, None);
            thread::sleep(Duration::from_millis(10));
        }
        match strip.status() {
            StripStatus::Unavailable(msg) => assert!(msg.contains("FFmpeg"), "msg={msg}"),
            other => panic!("expected Unavailable, got {other:?}"),
        }
        assert_eq!(strip.cached_frame_count(), 0);

        // Simulate user installing FFmpeg without changing project ID, path, or duration.
        ffmpeg_installed.store(true, Ordering::Release);
        assert!(
            !strip.sync(&snap, None),
            "unavailable state must not busy-loop without retry"
        );
        assert!(matches!(strip.status(), StripStatus::Unavailable(_)));

        // Explicit retry restores thumbnails without changing project or path.
        assert!(strip.retry(&snap, None));
        assert_eq!(strip.status(), &StripStatus::Active);
        let deadline = Instant::now() + Duration::from_secs(3);
        while slots.iter().any(|s| strip.pixels_for_slot(s).is_none()) {
            assert!(
                Instant::now() < deadline,
                "thumbnails did not recover after retry"
            );
            strip.sync(&snap, None);
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(strip.status(), &StripStatus::Active);
        assert_eq!(
            first_pixel_rgba(strip.pixels_for_slot(&slots[0]).unwrap()),
            [30, 180, 90, 255]
        );

        // Subcase B: Missing media file -> Unavailable -> file restored at same path -> retry -> Active.
        let missing_path = dir.join("restored_later.mp4");
        let missing_snap = Engine::new(Project {
            id: "retry-missing-file".into(),
            duration_ms: 60_000,
            media_path: Some(missing_path.to_string_lossy().into_owned()),
            ..Project::default()
        })
        .snapshot();
        let mut missing_strip = ThumbnailStrip::with_extractor(extractor, Duration::ZERO);
        missing_strip.observe_graph_width(720.0);
        missing_strip.sync(&missing_snap, None);
        assert!(matches!(
            missing_strip.status(),
            StripStatus::Unavailable(msg) if msg.contains("not found")
        ));

        std::fs::write(&missing_path, b"restored-video-bytes").unwrap();
        assert!(missing_strip.retry(&missing_snap, None));
        assert_eq!(missing_strip.status(), &StripStatus::Active);
        let deadline = Instant::now() + Duration::from_secs(3);
        while slots
            .iter()
            .any(|s| missing_strip.pixels_for_slot(s).is_none())
        {
            assert!(
                Instant::now() < deadline,
                "restored media did not decode after retry"
            );
            missing_strip.sync(&missing_snap, None);
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            first_pixel_rgba(missing_strip.pixels_for_slot(&slots[0]).unwrap()),
            [30, 180, 90, 255]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn media_replacement_at_same_path_invalidates_stale_frames_and_avoids_per_frame_stat() {
        let dir = std::env::temp_dir().join(format!(
            "cliptit-thumb-replace-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let media = dir.join("same_path.mp4");
        std::fs::write(&media, b"version-1-bytes").unwrap();

        let color_tag = Arc::new(std::sync::atomic::AtomicU8::new(1));
        let color_ref = color_tag.clone();
        let extractor: FrameExtractor = Arc::new(move |_path, _time_ms, _dur, cancelled| {
            if cancelled() {
                return None;
            }
            let rgba = match color_ref.load(Ordering::Acquire) {
                1 => solid_rgba(220, 20, 20),
                2 => solid_rgba(20, 220, 40),
                _ => solid_rgba(20, 40, 220),
            };
            Some(FrameOutcome::Frame(rgba))
        });

        let mut snap = Engine::new(Project {
            id: "same-path-proj".into(),
            duration_ms: 60_000,
            media_path: Some(media.to_string_lossy().into_owned()),
            ..Project::default()
        })
        .snapshot();
        let (_, slots) = plan_slots(60_000, 0, 60_000, 720.0);

        // 1. Bounded cadence avoids filesystem stat on every animation frame.
        let mut bounded = ThumbnailStrip::with_extractor_and_recheck(
            extractor.clone(),
            Duration::ZERO,
            Duration::from_secs(60),
        );
        bounded.observe_graph_width(720.0);
        bounded.sync(&snap, None);
        let deadline = Instant::now() + Duration::from_secs(3);
        while slots.iter().any(|s| bounded.pixels_for_slot(s).is_none()) {
            assert!(Instant::now() < deadline, "v1 frames did not decode");
            bounded.sync(&snap, None);
            thread::sleep(Duration::from_millis(10));
        }
        let checks_after_init = bounded.metadata_check_count;
        assert_eq!(checks_after_init, 1);
        for _ in 0..60 {
            assert!(!bounded.sync(&snap, None));
        }
        assert_eq!(
            bounded.metadata_check_count, checks_after_init,
            "metadata must not be re-statted on every animation frame"
        );

        // 2. Overwriting the same file path (same project ID, path, duration, and revision)
        //    clears stale pixels on bounded recheck and decodes with fresh SourceIdentity.
        let mut strip = ThumbnailStrip::with_extractor_and_recheck(
            extractor,
            Duration::ZERO,
            Duration::from_millis(20),
        );
        strip.observe_graph_width(720.0);
        strip.sync(&snap, None);
        let deadline = Instant::now() + Duration::from_secs(3);
        while slots.iter().any(|s| strip.pixels_for_slot(s).is_none()) {
            assert!(
                Instant::now() < deadline,
                "initial v1 frames did not decode"
            );
            strip.sync(&snap, None);
            thread::sleep(Duration::from_millis(10));
        }
        let old_identity = strip.source.clone().expect("v1 identity");
        assert_eq!(
            first_pixel_rgba(strip.pixels_for_slot(&slots[0]).unwrap()),
            [220, 20, 20, 255]
        );

        // Overwrite with new length/content at identical path and keep snap unchanged.
        color_tag.store(2, Ordering::Release);
        std::fs::write(&media, b"version-2-replaced-with-different-length").unwrap();
        thread::sleep(Duration::from_millis(25));

        // Simulate State::refresh() calling reset_if_source_changed() before sync().
        assert!(
            strip.reset_if_source_changed(&snap),
            "same-path replacement must invalidate cached frames"
        );
        assert_eq!(
            strip.cached_frame_count(),
            0,
            "stale pixels must disappear immediately upon replacement detection"
        );
        assert!(strip.pixels_for_slot(&slots[0]).is_none());
        let v2_identity = strip.source.clone().expect("v2 identity");
        assert_ne!(
            v2_identity, old_identity,
            "new decode must use fresh SourceIdentity"
        );
        assert_ne!(v2_identity.file_len, old_identity.file_len);

        // Even though reset_if_source_changed already ran, sync must still report visual change
        // and schedule fresh decode for v2.
        assert!(strip.sync(&snap, None));
        let deadline = Instant::now() + Duration::from_secs(3);
        while slots.iter().any(|s| strip.pixels_for_slot(s).is_none()) {
            assert!(Instant::now() < deadline, "v2 frames did not decode");
            strip.sync(&snap, None);
            thread::sleep(Duration::from_millis(10));
        }
        for slot in &slots {
            assert_eq!(
                first_pixel_rgba(strip.pixels_for_slot(slot).unwrap()),
                [20, 220, 40, 255],
                "every visible slot must reflect replacement media, not stale v1 pixels"
            );
        }

        // 3. Same-length replacement with changed mtime plus a project_revision bump triggers
        //    immediate invalidation even before the periodic interval elapses.
        strip.metadata_recheck_interval = Duration::from_secs(60);
        color_tag.store(3, Ordering::Release);
        let same_len_payload = b"version-3-same-len-exact-40-byte-buffer!";
        assert_eq!(
            same_len_payload.len(),
            b"version-2-replaced-with-different-length".len()
        );
        {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&media)
                .unwrap();
            use std::io::Write;
            let mut writer = &file;
            writer.write_all(same_len_payload).unwrap();
            file.set_modified(std::time::SystemTime::now() + Duration::from_secs(10))
                .unwrap();
        }
        snap.project_revision = snap.project_revision.wrapping_add(1);
        assert!(strip.sync(&snap, None));
        assert_eq!(strip.cached_frame_count(), 0);
        let v3_identity = strip.source.clone().expect("v3 identity");
        assert_eq!(v3_identity.file_len, v2_identity.file_len);
        assert_ne!(v3_identity.modified_nanos, v2_identity.modified_nanos);

        let deadline = Instant::now() + Duration::from_secs(3);
        while slots.iter().any(|s| strip.pixels_for_slot(s).is_none()) {
            assert!(Instant::now() < deadline, "v3 frames did not decode");
            strip.sync(&snap, None);
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            first_pixel_rgba(strip.pixels_for_slot(&slots[0]).unwrap()),
            [20, 40, 220, 255]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_in_flight_decode_from_old_file_identity_is_rejected_after_same_path_replacement() {
        let dir = std::env::temp_dir().join(format!(
            "cliptit-thumb-inflight-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let media = dir.join("inflight.mp4");
        std::fs::write(&media, b"old-file-v1").unwrap();

        let (started_tx, started_rx) = mpsc::channel::<()>();
        let release_old = Arc::new(AtomicBool::new(false));
        let release_old_ref = release_old.clone();
        let phase = Arc::new(std::sync::atomic::AtomicU8::new(1));
        let phase_ref = phase.clone();

        let extractor: FrameExtractor = Arc::new(move |_path, time_ms, _dur, cancelled| {
            if phase_ref.load(Ordering::Acquire) == 1 {
                if time_ms == 0 {
                    let _ = started_tx.send(());
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while !release_old_ref.load(Ordering::Acquire)
                        && !cancelled()
                        && Instant::now() < deadline
                    {
                        thread::sleep(Duration::from_millis(5));
                    }
                }
                // Deliberately return a frame even if cancelled on race boundary to verify
                // drain_worker also enforces generation + SourceIdentity rejection.
                return Some(FrameOutcome::Frame(solid_rgba(250, 10, 10)));
            }
            if cancelled() {
                return None;
            }
            Some(FrameOutcome::Frame(solid_rgba(10, 210, 250)))
        });

        let snap = Engine::new(Project {
            id: "inflight-replace".into(),
            duration_ms: 60_000,
            media_path: Some(media.to_string_lossy().into_owned()),
            ..Project::default()
        })
        .snapshot();
        let (_, slots) = plan_slots(60_000, 0, 60_000, 720.0);

        let mut strip = ThumbnailStrip::with_extractor_and_recheck(
            extractor,
            Duration::ZERO,
            Duration::from_millis(20),
        );
        strip.observe_graph_width(720.0);
        strip.sync(&snap, None);
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("old worker batch should start");

        // Replace media at same path while v1 decode is in-flight.
        std::fs::write(&media, b"new-file-v2-with-more-bytes").unwrap();
        phase.store(2, Ordering::Release);
        release_old.store(true, Ordering::Release);
        thread::sleep(Duration::from_millis(25));

        assert!(strip.sync(&snap, None));
        let deadline = Instant::now() + Duration::from_secs(3);
        while slots.iter().any(|s| strip.pixels_for_slot(s).is_none()) {
            assert!(Instant::now() < deadline, "fresh v2 frames did not decode");
            strip.sync(&snap, None);
            thread::sleep(Duration::from_millis(10));
        }
        for slot in &slots {
            assert_eq!(
                first_pixel_rgba(strip.pixels_for_slot(slot).unwrap()),
                [10, 210, 250, 255],
                "stale v1 in-flight frame must never populate fresh v2 strip"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn canceled_viewport_terminal_results_are_fenced_while_same_source_frames_remain_cacheable() {
        let dir = std::env::temp_dir().join(format!(
            "cliptit-thumb-vp-fence-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let media = dir.join("viewport_fence.mp4");
        std::fs::write(&media, b"viewport-fence-media-bytes").unwrap();

        let (vp1_failed_tx, vp1_failed_rx) = mpsc::channel::<()>();
        let vp1_failures = Arc::new(AtomicUsize::new(0));
        let vp1_failures_ref = vp1_failures.clone();
        let extractor: FrameExtractor = Arc::new(move |_path, time_ms, _dur, cancelled| {
            if cancelled() {
                return None;
            }
            if time_ms < 60_000 {
                if vp1_failures_ref.fetch_add(1, Ordering::AcqRel) == 2 {
                    let _ = vp1_failed_tx.send(());
                }
                return Some(FrameOutcome::Failed);
            }
            Some(FrameOutcome::Frame(solid_rgba(40, 190, 120)))
        });

        let engine = Engine::new(Project {
            id: "vp-fence-proj".into(),
            duration_ms: 600_000,
            media_path: Some(media.to_string_lossy().into_owned()),
            ..Project::default()
        });
        engine
            .execute_json(serde_json::json!({
                "command": "set_zoom",
                "start_ms": 0,
                "end_ms": 60_000
            }))
            .unwrap();
        let snap_vp1 = engine.snapshot();

        let mut strip = ThumbnailStrip::with_extractor(extractor, Duration::from_millis(40));
        strip.observe_graph_width(720.0);

        // 1. Dispatch viewport 1 (gen 1) and wait until its 3 failing probes queue Failed + Unavailable.
        strip.sync(&snap_vp1, None);
        vp1_failed_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("viewport 1 should hit 3 failing probes");
        // Give the worker a brief moment to enqueue the resulting Unavailable message.
        thread::sleep(Duration::from_millis(20));

        // 2. Switch to viewport 2 before draining viewport 1's Unavailable.
        engine
            .execute_json(serde_json::json!({
                "command": "set_zoom",
                "start_ms": 300_000,
                "end_ms": 360_000
            }))
            .unwrap();
        let snap_vp2 = engine.snapshot();
        let (_, slots_vp2) = plan_slots(600_000, 300_000, 360_000, 720.0);

        strip.sync(&snap_vp2, None);
        assert_eq!(
            strip.status(),
            &StripStatus::Active,
            "queued Unavailable from canceled viewport must not abort the new viewport"
        );
        assert!(
            strip.failed.is_empty(),
            "queued Failed timestamps from canceled viewport must be fenced"
        );
        assert!(
            strip.pending_dispatch.is_some(),
            "debounced viewport 2 dispatch must stay scheduled"
        );
        assert!(
            strip.min_status_generation > 1,
            "viewport cancellation must advance min_status_generation past gen 1"
        );
        assert_eq!(
            strip.min_accepted_generation, 0,
            "same-source pixel cache fence must stay at 0 across viewport cancellation"
        );

        // 3. Reproduce the exact post-drain / pre-cancel race window: gen-1 Failed and Unavailable
        //    arrive on the next poll while viewport 2 is still debouncing, along with a late
        //    same-source gen-1 Frame.
        let same_source = strip.source.clone().expect("active source identity");
        assert!(
            !strip.apply_decode_result(DecodeResult::Failed {
                generation: 1,
                source: same_source.clone(),
                time_ms: slots_vp2[0].sample_ms,
            }),
            "late Failed from canceled viewport must be rejected"
        );
        assert!(
            strip.failed.is_empty(),
            "late Failed from canceled viewport must not poison failed timestamps"
        );
        assert!(
            !strip.apply_decode_result(DecodeResult::Unavailable {
                generation: 1,
                source: same_source.clone(),
                reason: "Video thumbnails could not be decoded from this media file.".into(),
            }),
            "late Unavailable from canceled viewport must be rejected"
        );
        assert_eq!(
            strip.status(),
            &StripStatus::Active,
            "late Unavailable must not lock strip into Unavailable before Retry"
        );
        assert!(
            strip.apply_decode_result(DecodeResult::Frame {
                generation: 1,
                source: same_source.clone(),
                time_ms: 12_000,
                rgba: solid_rgba(15, 95, 210),
            }),
            "late valid pixel frame for the same source remains eligible for cache reuse"
        );
        assert!(strip.frames.contains_key(&12_000));

        // 4. After debounce expires, viewport 2 dispatches and decodes without requiring Retry.
        thread::sleep(Duration::from_millis(50));
        let deadline = Instant::now() + Duration::from_secs(3);
        while slots_vp2.iter().any(|s| strip.pixels_for_slot(s).is_none()) {
            assert!(
                Instant::now() < deadline,
                "viewport 2 failed to decode after canceled viewport 1 error"
            );
            strip.sync(&snap_vp2, None);
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(strip.status(), &StripStatus::Active);
        assert_eq!(
            first_pixel_rgba(strip.pixels_for_slot(&slots_vp2[0]).unwrap()),
            [40, 190, 120, 255]
        );

        // 5. Explicit retry still advances min_accepted_generation and rejects stale frames too.
        let pre_retry_gen = strip.min_status_generation;
        assert!(strip.retry(&snap_vp2, None));
        assert!(
            strip.min_accepted_generation > pre_retry_gen,
            "retry must advance source/frame generation fence"
        );
        assert!(
            !strip.apply_decode_result(DecodeResult::Frame {
                generation: pre_retry_gen,
                source: same_source,
                time_ms: 12_000,
                rgba: solid_rgba(15, 95, 210),
            }),
            "stale frame from before retry must be rejected"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    struct LauncherTestDir {
        path: PathBuf,
    }

    #[cfg(unix)]
    impl LauncherTestDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "cliptit-thumb-launcher-{name}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn write_executable(&self, name: &str, body: &str) -> PathBuf {
            use std::os::unix::fs::PermissionsExt;
            let script = self.path.join(name);
            std::fs::write(&script, body).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            script
        }
    }

    #[cfg(unix)]
    impl Drop for LauncherTestDir {
        fn drop(&mut self) {
            for name in ["launcher.pid", "descendant.pid"] {
                if let Ok(pid) = std::fs::read_to_string(self.path.join(name)) {
                    let pid = pid.trim();
                    if !pid.is_empty() {
                        let _ = Command::new("/bin/kill")
                            .args(["-9", pid])
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null())
                            .status();
                    }
                }
            }
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[cfg(unix)]
    fn unix_pid_alive(pid: &str) -> bool {
        Command::new("ps")
            .args(["-o", "stat=", "-p", pid])
            .output()
            .is_ok_and(|output| {
                let stat = String::from_utf8_lossy(&output.stdout);
                output.status.success() && !stat.trim().is_empty() && !stat.trim().starts_with('Z')
            })
    }

    #[cfg(unix)]
    fn wait_for_file(path: &Path) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !path.exists() {
            assert!(
                Instant::now() < deadline,
                "expected {} to appear",
                path.display()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    fn assert_pid_stopped(path: &Path) {
        let pid = std::fs::read_to_string(path)
            .unwrap_or_else(|err| panic!("failed reading {}: {err}", path.display()));
        let pid = pid.trim();
        assert!(!pid.is_empty(), "empty pid in {}", path.display());
        let deadline = Instant::now() + Duration::from_secs(3);
        while unix_pid_alive(pid) {
            assert!(
                Instant::now() < deadline,
                "leaked process pid={pid} from {}",
                path.display()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(unix)]
    #[test]
    fn disposable_launcher_parent_exit_with_sleeping_descendant_does_not_hang_or_leak() {
        // Case A: parent launcher exits immediately while sleeping descendant retains stdout.
        let dir_stdout = LauncherTestDir::new("parent-exit-stdout");
        let launcher_stdout = dir_stdout.write_executable(
            "fake_ffmpeg_stdout.sh",
            "#!/bin/sh\nd=\"${0%/*}\"\nsleep 30 2>/dev/null &\necho $! > \"$d/descendant.pid\"\nexit 1\n",
        );
        let started = Instant::now();
        let outcome = run_ffmpeg_frame_with_timeout(
            &launcher_stdout,
            "dummy.mp4",
            1_000,
            Duration::from_secs(5),
            &|| false,
        );
        assert!(matches!(outcome, Some(FrameOutcome::Failed)), "{outcome:?}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "stdout-retaining descendant stalled extraction for {:?}",
            started.elapsed()
        );
        assert_pid_stopped(&dir_stdout.path.join("descendant.pid"));

        // Case B: parent launcher exits immediately while sleeping descendant retains stderr.
        let dir_stderr = LauncherTestDir::new("parent-exit-stderr");
        let launcher_stderr = dir_stderr.write_executable(
            "fake_ffmpeg_stderr.sh",
            "#!/bin/sh\nd=\"${0%/*}\"\nsleep 30 >/dev/null &\necho $! > \"$d/descendant.pid\"\nexit 1\n",
        );
        let started = Instant::now();
        let outcome = run_ffmpeg_frame_with_timeout(
            &launcher_stderr,
            "dummy.mp4",
            1_000,
            Duration::from_secs(5),
            &|| false,
        );
        assert!(matches!(outcome, Some(FrameOutcome::Failed)), "{outcome:?}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "stderr-retaining descendant stalled extraction for {:?}",
            started.elapsed()
        );
        assert_pid_stopped(&dir_stderr.path.join("descendant.pid"));
    }

    #[cfg(unix)]
    #[test]
    fn disposable_launcher_timeout_and_shutdown_stop_descendants_promptly() {
        const HANGING_LAUNCHER: &str = "#!/bin/sh\nd=\"${0%/*}\"\necho $$ > \"$d/launcher.pid\"\nsleep 30 &\necho $! > \"$d/descendant.pid\"\n: > \"$d/ready\"\nsleep 30\n";

        // Subcase A: extraction timeout stops both launcher and sleeping descendant promptly.
        let dir_timeout = LauncherTestDir::new("timeout");
        let launcher_timeout =
            dir_timeout.write_executable("fake_ffmpeg_timeout.sh", HANGING_LAUNCHER);
        let started = Instant::now();
        let outcome = run_ffmpeg_frame_with_timeout(
            &launcher_timeout,
            "dummy.mp4",
            1_000,
            Duration::from_millis(600),
            &|| false,
        );
        assert!(matches!(outcome, Some(FrameOutcome::Failed)), "{outcome:?}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "timeout took {:?}",
            started.elapsed()
        );
        assert!(
            dir_timeout.path.join("ready").exists(),
            "launcher should have spawned its sleeping descendant before timeout"
        );
        assert_pid_stopped(&dir_timeout.path.join("launcher.pid"));
        assert_pid_stopped(&dir_timeout.path.join("descendant.pid"));

        // Subcase B: cancellation flag stops launcher and descendant promptly without hanging.
        let dir_cancel = LauncherTestDir::new("cancel");
        let launcher_cancel =
            dir_cancel.write_executable("fake_ffmpeg_cancel.sh", HANGING_LAUNCHER);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = cancel.clone();
        let launcher_bg = launcher_cancel.clone();
        let handle = thread::spawn(move || {
            run_ffmpeg_frame_with_timeout(
                &launcher_bg,
                "dummy.mp4",
                1_000,
                EXTRACT_TIMEOUT,
                &|| cancel_bg.load(Ordering::Acquire),
            )
        });
        wait_for_file(&dir_cancel.path.join("ready"));
        let started = Instant::now();
        cancel.store(true, Ordering::Release);
        let outcome = handle.join().unwrap();
        assert!(
            outcome.is_none(),
            "cancelled call must return None: {outcome:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "cancellation took {:?}",
            started.elapsed()
        );
        assert_pid_stopped(&dir_cancel.path.join("launcher.pid"));
        assert_pid_stopped(&dir_cancel.path.join("descendant.pid"));

        // Subcase C: ThumbnailStrip::shutdown() (called by on_quit) joins worker promptly
        // and cleans up both launcher and descendant processes.
        let dir_shutdown = LauncherTestDir::new("shutdown");
        let launcher_shutdown =
            dir_shutdown.write_executable("fake_ffmpeg_shutdown.sh", HANGING_LAUNCHER);
        let media = dir_shutdown.path.join("clip.mp4");
        std::fs::write(&media, b"shutdown-regression-media").unwrap();
        let launcher_ref = Arc::new(launcher_shutdown);
        let extractor: FrameExtractor = Arc::new(move |path, time_ms, _dur, cancelled| {
            run_ffmpeg_frame_with_timeout(&launcher_ref, path, time_ms, EXTRACT_TIMEOUT, cancelled)
        });
        let snap = Engine::new(Project {
            id: "shutdown-proj".into(),
            duration_ms: 60_000,
            media_path: Some(media.to_string_lossy().into_owned()),
            ..Project::default()
        })
        .snapshot();
        let mut strip = ThumbnailStrip::with_extractor(extractor, Duration::ZERO);
        strip.observe_graph_width(720.0);
        strip.sync(&snap, None);
        wait_for_file(&dir_shutdown.path.join("ready"));

        let started = Instant::now();
        strip.shutdown();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "ThumbnailStrip::shutdown took {:?}",
            started.elapsed()
        );
        assert_pid_stopped(&dir_shutdown.path.join("launcher.pid"));
        assert_pid_stopped(&dir_shutdown.path.join("descendant.pid"));
    }
}
