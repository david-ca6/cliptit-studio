# Timeline Performance

This document records the measured CPU and render-instance cost of rendering the source timeline for a 4-hour VOD before and after caching stable lanes and bounding per-frame geometry.

## Root Cause

Before optimization, `crates/cliptit-studio/src/ui/timeline.rs` rebuilt every timeline lane from scratch on every 30 fps playhead tick:

1. `cliptit_core::chat_buckets` ran across the entire VOD on every frame. When zoomed to a 30-second window (`bucket_ms = 1_000`), each frame allocated 14,400 `HashSet<&str>` buckets and hashed all 100,000 chat messages.
2. `project.classifications` appended one `Shape::rect` per band directly into the waveform `Shape`. A 4-hour YAMNet run produces 30,000+ hops (including `Unknown` frames), creating 33,000+ overlapping sub-pixel quads per frame.
3. `project.waveform` scanned peaks linearly, selected mip levels with an order-dependent `.last()` call, and used inclusive lower bounds (`p.end_ms >= start`, `b.end_ms >= start`) that let adjacent off-screen peaks and chat spikes bleed into the visible viewport.

## Changes Implemented

Files modified or added:
- `crates/cliptit-studio/src/ui/timeline.rs`
- `crates/cliptit-studio/src/ui/timeline_perf.rs`

Summary of optimizations:
- **Per-window `rune::memo` lane caching (no global static cache):** Stable source lanes memoize on `(project_id, source_revision, duration_ms, is_demo, start_ms, end_ms, width_bits)`. The marker overlay also uses `project_revision`. The combined chat lane (`timeline-chat-lanes`) adds `chat_delay_ms` and invokes canonical `cliptit_core::chat_buckets` once per cache miss for both activity and engagement lanes. Each Rune window owns its own `MemoCache`, so multiple projects and scenes invalidate cleanly without cross-talk.
- **Lightweight per-frame playhead and accessibility layer:** The three seek sliders (`waveform`, `activity`, `engagement`) rebuild outside `memo` each frame with zero shape ops so AccessKit `range_value` stays current on every tick. The playhead overlay draws only an optional selection range tint plus the 2-op playhead line and triangle.
- **Order-independent mip selection and binary search:** `select_waveform_peaks` chooses the maximum `bucket_ms <= span_ms / graph_w` independent of `waveform_levels` input order, falling back to the finest available resolution when zoomed in past all levels. `visible_waveform_slice` and `visible_chat_buckets` use `partition_point` with strict half-open bounds (`end_ms > start && start_ms < end`).
- **Bounded visible classification paint and accessible legend:** `summarize_visible_classes` filters bands strictly to `[start_ms, end_ms)`, coalesces competing bands per pixel column, and run-length merges adjacent columns into at most `ceil(graph_w)` rects. `Unknown` spans remain visible where no higher-confidence class covers a column and appear in the accessible gutter legend (`waveform-class-legend`) and hover tooltip (`.help`) with peak confidence percentages.
- **Stable marker keys:** Clip candidate markers set `.key(format!("marker-{}", marker.id))`, removing Rune's unkeyed-sibling-shift warning on zoom.

## Benchmark Environment and Dataset

All measurements ran natively on the same host with Rune's headless `Runtime` (`Env::new(true, 1.0)`), with no browser tools, servers, external media, or ML weights:

- **Host:** Apple M3 (8 cores), macOS / Darwin 25.6.0 (`arm64`)
- **Toolchain:** `rustc 1.100.1`, `cargo 1.100.1`, Rune `6aa5403a`
- **Date:** 2026-12-10
- **Metrics:** OS thread CPU time via `rune::thread_cpu_mark` / `rune::thread_cpu_since`, wall time via `std::time::Instant`, and emitted GPU primitive count via `Runtime::instances().len()` across 30 consecutive warm playhead frames (`sync_position` advancing 33 ms per frame).
- **Synthetic 4-hour demo dataset (`synthetic_4h_demo_project`, marked `is_demo: true`):**
  - Duration: `14,400,000 ms` (4 hours)
  - Chat: `100,000` ordered messages across `2,000` distinct `author_id`s
  - Waveform: `144,000` base peaks (`100 ms`) plus 4 mip levels (`100 ms`, `1_000 ms`, `10_000 ms`, `100_000 ms`)
  - Classifications: `33,000` bands across `30,000` `480 ms` hops (`Speech (demo)`, `Laughter (demo)`, `Music (demo)`, and `Unknown`)
  - Markers: `60` clip candidates; Transcript: `480` 30-second spans

## Measured Results

### Primary Comparison: Isolated Timeline Runtime (`1480x310`)

The isolated timeline `Runtime` renders `timeline::view` directly, removing variance from concurrent edits in `sources.rs` and `workspace.rs`.

#### Release Profile (`cargo test --release`, optimized native binary)

| Scenario | Before Warm Mean CPU | After Warm Mean CPU | Speedup | Before Warm Median CPU | After Warm Median CPU | GPU Instances (Before -> After) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Full 4h overview (`[0, 14_400_000)`) | 9.746 ms | 0.052 ms | 187.4x | 9.719 ms | 0.042 ms | 35,063 -> 2,085 (-94.1%) |
| 30s zoom window (`[7_200_000, 7_230_000)`) | 3.155 ms | 0.079 ms | 39.9x | 3.120 ms | 0.038 ms | 1,767 -> 1,743 (-1.4%) |

Cold-miss frame CPU (after optimization, release): `17.017 ms` on initial full 4h `Runtime` cold build (including initial glyph shaping), `4.197 ms` on `30s` zoom miss (dominated by canonical `cliptit_core::chat_buckets` over 100k messages into 14,400 buckets). Warm 30 fps playhead frames drop to ~40 microseconds (p95: `0.058 ms` full 4h, `0.229 ms` 30s zoom).

#### Debug Profile (`cargo test`, unoptimized)

| Scenario | Before Warm Mean CPU | After Warm Mean CPU | Speedup | Before Warm Median CPU | After Warm Median CPU | GPU Instances (Before -> After) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Full 4h overview (`[0, 14_400_000)`) | 72.146 ms | 3.343 ms | 21.6x | 72.055 ms | 3.313 ms | 35,063 -> 2,085 (-94.1%) |
| 30s zoom window (`[7_200_000, 7_230_000)`) | 29.533 ms | 1.972 ms | 15.0x | 29.164 ms | 1.692 ms | 1,767 -> 1,743 (-1.4%) |

Cold-miss frame CPU (after optimization, debug): `88.082 ms` on initial full 4h build, `34.807 ms` on 30s zoom miss.

### Reference Snapshot: Full Studio App View (`1480x940`, 2026-12-10)

Full-app numbers include `sources.rs`, `workspace.rs`, and `ui.rs`. Because the side-by-side cached `source_table` refactor landed on 2026-12-10 between the pre-change baseline and the final release run, isolated timeline measurements above are the primary attribution for timeline changes:

| Scenario & Profile | Before Warm Mean CPU | After (Timeline Only) | After (Timeline + Source Table) | GPU Instances (Before -> After) |
| --- | ---: | ---: | ---: | ---: |
| Full 4h overview -- release | 18.140 ms | 7.690 ms | 0.492 ms | 36,229 -> 3,244 |
| 30s zoom window -- release | 11.018 ms | 7.597 ms | 0.502 ms | 2,936 -> 2,905 |
| Full 4h overview -- debug | 101.530 ms | 22.932 ms | -- | 36,229 -> 3,251 |
| 30s zoom window -- debug | 50.960 ms | 21.749 ms | -- | 2,936 -> 2,912 |

## Cold Pan and Zoom Optimization (Windowed Core Analytics and Source-Revision Index)

After warm playback caching landed, cold viewport invalidations during continuous panning or zooming still invoked `cliptit_core::chat_buckets` across the entire VOD (allocating up to 14,400 `HashSet<&str>` buckets and hashing all 100,000 chat messages at 30s zoom) and linearly scanned all 33,000 classification bands with per-band lowercase allocations.

### Changes Implemented

Files modified:
- `crates/cliptit-core/src/model.rs`
- `crates/cliptit-core/tests/core.rs`
- `crates/cliptit-studio/src/ui.rs`
- `crates/cliptit-studio/src/ui/timeline.rs`
- `crates/cliptit-studio/src/ui/timeline_perf.rs`

Summary of optimizations:
- **Canonical windowed chat analytics in `cliptit-core`:** Added `chat_buckets_in_range(project, bucket_ms, delay_ms, start_ms, end_ms)` and upgraded `chat_buckets` to stream ordered chat through one reusable `HashSet<&str>` (with automatic fallback for unvalidated unsorted chat). `chat_buckets_in_range` allocates only the canonical buckets overlapping half-open `[start_ms, end_ms)` and binary-searches ordered `project.chat` to the exact canonical edge-bucket bounds, preserving full-VOD counts, lane normalization scale, integer source time, signed `chat_delay_ms` clamping, and stable `author_id` deduplication. `Command::ChatAnalytics` and `Engine::chat_analytics` API semantics stay unchanged.
- **Canonical source-revision `ChatAnalyticsIndex` in `cliptit-core`:** Interns stable `author_key()` values into dense `u32` IDs alongside sorted raw `time_ms` timestamps (zero cloned strings). Queries map source bucket bounds directly to raw `time_ms` via integer arithmetic and count distinct authors using either a generation-stamped `Vec<u32>` (when `unique_authors <= visible_messages`) or a compact per-bucket sort buffer (when `visible_messages < unique_authors`), bounding scratch memory to `O(visible_buckets + min(unique_authors, visible_messages))`.
- **Per-window `TimelineIndex` in `cliptit-studio` (no global UI cache):** Owned inside `State` alongside `SourceTable`, synced only when source identity or `source_revision` changes (not on pan, zoom, seek, resize, or `chat_delay_ms` shifts). Pairs `ChatAnalyticsIndex` with a 64-band block max-end segment tree (`ClassificationIndex`) over interned class metadata that preserves exact confidence and original-index tie-breaking, and removes heap allocations from `is_unknown_class`. `timeline-grid` memoizes strictly on `width.to_bits()`.

### Measured Cold Pan and Zoom Results

All cold pan/zoom measurements ran natively on the same Apple M3 host (`rustc 1.100.1`, Rune `6aa5403a`) against the 4-hour synthetic demo dataset (`14,400,000 ms`, `100,000` chat messages, `2,000` authors, `144,000` waveform peaks + 4 mip levels, `33,000` classification bands). Each scenario warms up font shaping once, then renders 30 consecutive cold viewport misses via `set_zoom`:
- **Full 4h cold pan:** 30 shifts of a `14,340,000 ms` window (`bucket_ms = 89,625 ms`, ~161 buckets, ~100k visible messages, ~33k visible classifications).
- **30s zoom cold pan:** 30 shifts of a `30,000 ms` unaligned window across the VOD (`bucket_ms = 1,000 ms`, <=31 buckets, ~208 visible messages, ~68 visible classifications).
- **Cold zoom sweep:** 30 geometric zoom steps from 4h (`14,400,000 ms`) down to `30,000 ms`.

#### Primary Comparison: Isolated Timeline Runtime (`1480x310`, Release)

| Scenario (30 cold frames) | Before Mean CPU | After Mean CPU | Speedup | Before Median CPU | After Median CPU | After p95 CPU | GPU Instances (Before -> After) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Full 4h cold pan | 6.270 ms | 0.841 ms | 7.5x | 6.223 ms | 0.791 ms | 1.033 ms | 2,079 -> 2,079 |
| 30s zoom cold pan | 3.066 ms | 0.257 ms | 11.9x | 3.005 ms | 0.199 ms | 0.470 ms | 1,746 -> 1,746 |
| Cold zoom sweep (4h -> 30s) | 4.373 ms | 0.503 ms | 8.7x | 4.423 ms | 0.490 ms | 0.956 ms | 1,744 -> 1,744 |

#### Isolated Stage Attribution (`graph_w = 1320.0`, Release, 30 frames)

| Stage | Before Mean CPU | After (Windowed Unindexed) | After (Indexed `TimelineIndex`) | Indexed Speedup |
| --- | ---: | ---: | ---: | ---: |
| Full 4h pan / chat analytics | 3.918 ms | 1.434 ms | 0.071 ms | 55.2x |
| Full 4h pan / classifications | 1.494 ms | -- | 0.159 ms | 9.4x |
| Full 4h pan / waveform | 0.008 ms | -- | 0.007 ms | 1.1x |
| 30s pan / chat analytics | 2.742 ms | 0.007 ms | 0.002 ms | 1,371x |
| 30s pan / classifications | 0.048 ms | -- | 0.006 ms | 8.0x |
| 30s pan / waveform | 0.005 ms | -- | 0.005 ms | 1.0x |

One-time `TimelineIndex::new` build cost per source revision (release): `1.954 ms` (`21.171 ms` in debug). It does not run during pan, zoom, seek, resize, or `chat_delay_ms` changes, and pays for itself on the first cold viewport miss.

Warm-frame check (`benchmark_4h_timeline_warm_frames`, release): `timeline_only_full_4h` warm mean CPU stayed at `0.048 ms` (median `0.041 ms`, 2,085 instances); `timeline_only_zoom_30s` cold-miss frame dropped from `4.342 ms` to `0.873 ms` (`5.0x`) while warm median stayed at `0.040 ms` (1,743 instances).

#### Debug Profile (`cargo test`, Isolated Timeline Runtime `1480x310`)

| Scenario (30 cold frames) | Before Mean CPU | After Mean CPU | Speedup | Before Median CPU | After Median CPU |
| --- | ---: | ---: | ---: | ---: | ---: |
| Full 4h cold pan | 57.921 ms | 8.085 ms | 7.2x | 57.661 ms | 7.784 ms |
| 30s zoom cold pan | 30.107 ms | 3.177 ms | 9.5x | 29.573 ms | 2.623 ms |
| Cold zoom sweep (4h -> 30s) | 40.988 ms | 5.130 ms | 8.0x | 42.085 ms | 4.668 ms |

Debug stage attribution (30 frames): full 4h pan chat analytics `35.517 ms -> 0.521 ms` (`15.584 ms` windowed unindexed), classifications `15.154 ms -> 1.109 ms`; 30s pan chat analytics `25.963 ms -> 0.009 ms` (`0.038 ms` windowed unindexed), classifications `0.259 ms -> 0.033 ms`.

#### Full Studio App View Reference (`1480x940`, 30 cold frames)

| Scenario & Profile | Before Mean CPU | After Mean CPU | Speedup | GPU Instances (Before -> After) |
| --- | ---: | ---: | ---: | ---: |
| Full 4h cold pan -- release | 6.838 ms | 1.286 ms | 5.3x | 3,204 -> 3,204 |
| 30s zoom cold pan -- release | 3.522 ms | 0.666 ms | 5.3x | 2,871 -> 2,871 |
| Full 4h cold pan -- debug | 66.890 ms | 17.105 ms | 3.9x | 3,204 -> 3,204 |
| 30s zoom cold pan -- debug | 39.320 ms | 12.179 ms | 3.2x | 2,871 -> 2,871 |

## Reproducing Measurements and Regression Checks

Run regression tests (debug):

```sh
cargo test -p cliptit-core -p cliptit-studio
```

Run the 4-hour synthetic VOD warm-frame and cold pan/zoom benchmarks (debug and release):

```sh
cargo test -p cliptit-studio benchmark_4h_timeline_ -- --ignored --nocapture --test-threads=1
cargo test -p cliptit-studio --release benchmark_4h_timeline_ -- --ignored --nocapture --test-threads=1
```

Build the native desktop binary:

```sh
cargo build -p cliptit-studio
```

## Residual Risks and Follow-Ups

- Marker edits reuse the source table, search results, and timeline analysis. The UI refreshes the marker list without copying the source arrays. The benchmark figures above predate this change.
- **Sorted peak and chat invariants:** `visible_waveform_slice` and unindexed `chat_buckets_in_range` use `partition_point`, assuming validated projects enforce ordered waveform peaks and chat timestamps (`Project::validate` enforces both in `cliptit-core`). `ChatAnalyticsIndex::new` and full-VOD `chat_buckets` handle unsorted chat safely even on unvalidated projects.
- **Color-to-label compression on dense views:** Pixel-column coalescing keeps the dominant (highest-confidence non-`Unknown`) class per column when zoomed out to 4 hours. Zooming in reveals fine-grained overlapping bands, and the gutter legend tooltip summarizes all visible classes and `Unknown` band counts.

## Native clip editor playback

On 2026-12-11, the macOS native debug build showed about 30 distinct pictures per second on a 30 fps test video with 150 Moments and three overlapping tracks. The same test at commit `02cb558` showed about 4. The result applies to this local synthetic fixture. Decoder startup, media format, hardware and cuts affect real VOD playback.

The old sequence clock advanced while the player was starting. Once the player fell behind, a new seek repeatedly interrupted decoding. The native editor now starts the clock when the visible decoder advances, with a 1.2 second timeout. It measures that delay to start muted players ahead of cuts. A standby player can take over a discontinuous cut on the same track. The preview uses up to four players. Concurrent cuts, cuts from source time zero and short segments can still require a cold seek.

### Native measurement

The test used a 20 second local H.264 video at 1280 x 720, 30 fps, with AAC audio and keyframes four seconds apart. Three 12 second segments started together at source offsets 0, 3 and 6 seconds. All three tracks had nonzero gain. The top track supplied the picture.

For both builds a temporary probe sampled the visible Rune player's `presented_time()` at each program sync. It counted changes in picture timestamp over sequence time 500 through 5500 ms. The interval excludes startup. Repeated samples of one frame count once. The signed lag is sequence time plus the visible track's source offset minus the timestamp of the picture. The UI redraw count alone cannot measure video playback.

| 150 Moments | Before | After |
| --- | ---: | ---: |
| Distinct pictures in 5 seconds, including boundary samples | 20 | 151 |
| Median picture lag | 231 ms | 10 ms |
| 95th percentile interval between new pictures | 300 ms | 48 ms |
| Longest observed interval | 300 ms | 50 ms |

A second test placed four 1500 ms segments on one track at source offsets 1000, 13333, 5433 and 17400 ms. Median picture lag in the three segments after the cuts was 64, 29 and 9 ms. The test measures the picture only. It does not measure audio phase or guarantee frame-accurate cut playback.

### UI CPU benchmark

The editor now builds only visible rows in the clip list. Rune updates time and playhead position without rebuilding the workspace on each clock sample. The view updates when the displayed player, active controls, effect values or timeline window change.

Run the following test to measure the UI thread without decoding media. Each sample covers a Rune frame in a 1480 x 940 window. The test collects 90 timed frames with three overlapping tracks.

```sh
cargo test --release -p cliptit-studio benchmark_editor_playback -- --ignored --nocapture
```

| Moments | Median CPU time before | Median after | P95 before | P95 after |
| ---: | ---: | ---: | ---: | ---: |
| 3 | 1.492 ms | 0.468 ms | 2.890 ms | 2.272 ms |
| 150 | 5.243 ms | 0.467 ms | 6.559 ms | 2.380 ms |
