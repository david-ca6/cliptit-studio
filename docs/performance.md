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
- **Per-window `rune::memo` lane caching (no global static cache):** Stable lanes (`timeline-header-and-markers`, `timeline-waveform-lane`, `timeline-navigator`, `timeline-grid`) memoize on `(project_id, project_revision, duration_ms, is_demo, start_ms, end_ms, width_bits)`. The combined chat lane (`timeline-chat-lanes`) adds `chat_delay_ms` and invokes canonical `cliptit_core::chat_buckets` once per cache miss for both activity and engagement lanes. Each Rune window owns its own `MemoCache`, so multiple projects and scenes invalidate cleanly without cross-talk.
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

## Reproducing Measurements and Regression Checks

Run regression tests (debug):

```sh
cargo test -p cliptit-studio
```

Run the 4-hour synthetic VOD benchmark (debug and release):

```sh
cargo test -p cliptit-studio benchmark_4h_timeline_warm_frames -- --ignored --nocapture
cargo test -p cliptit-studio --release benchmark_4h_timeline_warm_frames -- --ignored --nocapture
```

Build the native desktop binary:

```sh
cargo build -p cliptit-studio
```

## Residual Risks and Follow-Ups

- **Cold zoom/pan latency on 4h VODs:** While warm 30 fps playback no longer calls `chat_buckets`, dragging the Navigator continuously while zoomed to a tight window (`bucket_ms = 1_000`) changes `start_ms`/`end_ms` on every drag event and invokes `cliptit_core::chat_buckets` across the whole VOD (~4.2 ms in release). Adding a windowed `chat_buckets_in_range` API in `cliptit-core` later would eliminate full-VOD bucket allocation during pan without diverging from canonical core analytics.
- **Sorted peak invariant:** `visible_waveform_slice` uses `partition_point`, which assumes validated projects enforce strictly ordered non-overlapping waveform peaks (`Project::validate` checks this in `cliptit-core`).
- **Color-to-label compression on dense views:** Pixel-column coalescing keeps the dominant (highest-confidence non-`Unknown`) class per column when zoomed out to 4 hours. Zooming in reveals fine-grained overlapping bands, and the gutter legend tooltip summarizes all visible classes and `Unknown` band counts.
