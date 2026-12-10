# Independent Review (Neon)

Scope: `crates/cliptit-core/**`, `crates/cliptit-studio/**`, `helpers/**`.
Excludes in-progress items (`Engine::status` cheap polling, strict `Host` validation, bounded API shutdown, native GGUF dispatch) and already-tracked fixes (`pcm_chunks` nonzero audio PTS, UI `virtual_rows` growth, `classify` `model_path` contamination, keyboard focus/modal).

## Critical

### 1. Duration mismatches across helper operations cause `apply_artifact` to reject valid real-media results
- Files:
  - `helpers/cliptit_helper.py:383,552,595,639,744,805-806`
  - `crates/cliptit-core/src/jobs.rs:150-171`
  - `crates/cliptit-core/src/model.rs:218,243,252,280`
- Reproduction:
  1. Download a VOD with `download_vod` whose actual decoded audio is `180.42s` while `yt-dlp` `info.json` reports integer `duration: 180` (`duration_ms = 180000`), or probe a local MP4/AAC file where `ffprobe` `format.duration` rounds down (`3.0004 -> 3000`) while ffmpeg resampled PCM has 48001 samples (`waveform` ceiling -> `3001`).
  2. Run `waveform`, `transcribe`, `classify`, or `download_chat` (with any message at `time_ms >= duration_ms`, common for post-stream replay chat).
  3. `Project::validate()` rejects the entire artifact (`end_ms > duration_ms` or `message.time_ms >= duration_ms`).
  4. Additionally, in `classify` (`cliptit_helper.py:805-806`), a trailing frame with `< 16` samples (`< 1ms`) produces `start_ms == end_ms`, which fails `validate_range`. In `transcribe` (`cliptit_helper.py:639,744`), ASR models whose final word end time quantizes past the final partial chunk's exact sample duration fail `end_ms > offset_ms + chunk_ms` and abort the whole job.
- Proposed fix:
  - In `download_vod`, probe the downloaded file with `ffprobe` (or take `max(info_duration, probed_duration)`) instead of trusting `yt-dlp` integer seconds.
  - Pass `duration_ms` in helper requests or reconcile/clamp trailing audio-tail rounding (`<= 1` bucket/frame tolerance) and skip/count post-VOD chat messages past `duration_ms` (or update `project.duration_ms` when decoded audio is slightly longer than container metadata).
  - In `classify`, drop or clamp trailing `< 1ms` frames so `end_ms > start_ms`. In `transcribe`, allow small frame-stride tolerance on the final partial chunk and clamp to decoded source end without altering word start times.

### 2. Concurrent `download_vod` + `download_chat` and pre-media helper jobs always lose results
- Files:
  - `crates/cliptit-core/src/jobs.rs:133-172,175-204`
- Reproduction:
  1. Launch on a fresh project (`duration_ms == 0`).
  2. Start `download_vod` and `download_chat` for the same Twitch/YouTube URL (or run `waveform`/`transcribe` with an explicit `input_path` before probing media).
  3. If `download_chat` finishes first, `apply_artifact` fails validation because `project.duration_ms == 0`. If `download_vod` finishes first, `replace_project` mints a new random `project.id` and bumps `generation`, so `download_chat` fails as `JobStatus::Stale` (`ErrorCode::Conflict`).
- Proposed fix:
  - Fail fast in `start_job` when running source-attached analysis (`waveform`, `transcribe`, `classify`, `download_chat`) against an empty project (`duration_ms == 0`), or associate queued chat/media downloads by a shared acquisition/source ID that `media` application preserves instead of minting an unrelated ID.

### 3. Video preview plays silently, fails on downloaded `.mkv` VODs on macOS, and traps playback in loops or permanent pause
- Files:
  - `crates/cliptit-studio/src/ui.rs:220-253`
  - `helpers/cliptit_helper.py:538`
- Reproduction:
  1. Import any local MP4 and press Play: Rune's `Player::file` starts with `muted = true` (`rune-media/src/video/player.rs:139`), and `cliptit-studio` never calls `player.set_muted(false)` and provides no mute/volume control. Playback has no audio.
  2. Download a VOD with `download_vod`: `cliptit_helper.py:538` hardcodes `--merge-output-format mkv`. On macOS, Rune's `AVPlayer` fails on `.mkv` (`PlayerState::Failed`). `ui.rs:230-234` then re-sets `s.error` on every poll tick (making it undismissable) and forces `pause` on every Play attempt, blocking even timeline-only playback.
  3. Play a supported MP4 whose video stream ends slightly before `project.duration_ms`: `player.state()` enters `PlayerState::Ended` (`player.is_playing() == false`) while `engine.transport.playing` stays `true`. On the next poll, `ui.rs:241-242` calls `player.play()`, which restarts `Player` from `0.0s`, and `ui.rs:249` calls `sync_position(0)`, looping the VOD forever.
- Proposed fix:
  - Call `player.set_muted(false)` on player creation and add a mute/volume control in the transport bar.
  - Prefer MP4/AVPlayer-compatible remuxing (or stream selection) where possible, and handle audio-only files via `Player::audio`.
  - When `PlayerState::Failed` occurs, record the error once per `player_path` instead of re-asserting every poll, and allow software-clock timeline playback to continue without video.
  - Handle `PlayerState::Ended` explicitly by pausing `Engine` at `duration_ms` instead of calling `player.play()`.

### 4. Orphaned helper processes on exit/project switch and broken `SIGKILL` tree cleanup
- Files:
  - `crates/cliptit-core/src/jobs.rs:207,231,280-293`
  - `crates/cliptit-core/src/engine.rs:154-165`
  - `crates/cliptit-studio/src/main.rs:62-71`
  - `crates/cliptit-studio/Cargo.toml:17`
  - `helpers/cliptit_helper.py:277`
- Reproduction:
  1. Start a long job (`download_vod`, `waveform`, or `transcribe`).
  2. Switch projects (`load_project` / `load_demo`): `replace_project` bumps `generation` but never cancels active jobs in `state.controls`, so CPU/GPU/network jobs keep running until completion only to be discarded as `Stale`.
  3. Or press Ctrl+C / send `SIGTERM` in `--headless`, or close the GUI window: `process_group(0)` insulates the helper from terminal `SIGINT`, `ctrlc = "3"` omits the `termination` feature so `SIGTERM` bypasses the handler completely, and `Engine` has no shutdown cleanup for active jobs. Helpers keep running orphaned.
  4. If a helper hangs and Rust falls back to `libc::kill(-child.id(), SIGKILL)` (`jobs.rs:290`), child `ffmpeg`/`yt-dlp` processes spawned with `start_new_session=True` (`cliptit_helper.py:277`) live in separate process groups and survive orphaned.
- Proposed fix:
  - Cancel active jobs on `replace_project` (or expose explicit policy) and add an `Engine::shutdown()` called on headless exit and GUI shutdown that cancels and joins worker threads with a bounded timeout.
  - Enable `ctrlc = { version = "3", features = ["termination"] }`.
  - In `cliptit_helper.py`, keep child subprocesses in the helper's own process group (omit `start_new_session=True` when already in a dedicated process group from Rust, or track and signal child PGIDs before exit and avoid races between `Popen` and `ACTIVE_PROCESSES.add`).

## High

### 5. Transport sync race: seek overwrite, wall-clock drift during buffering, and `SyncPosition` revision churn
- Files:
  - `crates/cliptit-studio/src/ui.rs:211-253`
  - `crates/cliptit-core/src/engine.rs:128-138,290,348-349`
- Reproduction:
  1. While a video is playing, issue `POST /command {"command":"seek","position_ms":100000}` (or seek via timeline).
  2. In `ui.rs:236-251`, `poll` calls `player.seek(100.0)` and immediately in the same poll executes `if player.is_playing() && !player.is_seeking() { sync_position(player.time()) }`. Whenever `is_seeking()` is `false` (headless, unsupported backend, or before backend latches seek), `player.time()` still reports the pre-seek timestamp and immediately overwrites `engine.transport.position_ms` back to the old position.
  3. While `player` is loading or seeking near EOF, `engine.refresh_transport()` keeps advancing via wall clock and can hit `duration_ms` and auto-pause playback before the seek lands.
  4. `Command::SyncPosition` increments `state.revision` and serializes the entire `Snapshot` JSON (`engine.rs:348-349`) 30 times/second, which `ui.rs:249` discards before immediately cloning the full `Snapshot` a second time (`ui.rs:250`), without updating `changed`.
  5. `player.set_rate(...)` is sent on every poll tick regardless of whether rate changed.
- Proposed fix:
  - Skip `sync_position` on the same poll tick that issued `player.seek(...)` and while `player.state()` is `Loading`.
  - Separate `SyncPosition` from `state.revision` (or use a lightweight transport-only return value) and avoid wall-clock advancing past player decode while a video player is attached and active.
  - Only call `player.set_rate(...)` when the rate actually changes, and update `changed` if `sync_position` moved the playhead.

### 6. Inspector hides all job error messages and renders active Cancel buttons on finished jobs
- Files:
  - `crates/cliptit-studio/src/ui/workspace.rs:212-232`
  - `crates/cliptit-core/src/jobs.rs:77-87`
- Reproduction:
  1. Trigger any failing job from the Import dialog (for example, invalid URL, missing `yt-dlp`, or unprovisioned model).
  2. Open the Inspector: `workspace.rs:225` reads `info["message"]`, which does not exist on `Job` (the error lives at `job.error.message` and `job.error.details` / `job.diagnostics`). The UI shows only `operation / failed` with a blank line.
  3. Clicking the `Cancel job` button rendered next to a `succeeded` or `failed` job dispatches `cancel_job` and shows `No active job found`.
- Proposed fix:
  - Read directly from the typed `&Job` struct instead of round-tripping through `serde_json::to_value`.
  - Display `job.error.message` (plus code/details summary or tail of `diagnostics`) on failure, and render `Cancel job` only when `matches!(job.status, JobStatus::Queued | JobStatus::Running)`.

### 7. `run_helper` masks helper crashes as `File not found: artifact.json`
- Files:
  - `crates/cliptit-core/src/jobs.rs:253-257`
- Reproduction:
  1. Run a job where the helper exits nonzero before writing `artifact.json` (e.g., Python `< 3.11`, OOM/SIGSEGV in native ML libs, `argparse` failure, or invalid `output_dir`).
  2. Line 253 calls `read_json(artifact_path, MAX_PROJECT_BYTES)?` before checking `status.success()`, returning `ErrorCode::NotFound` (`File not found: .../artifact.json`) instead of `ErrorCode::JobFailed` with the exit status and stderr diagnostics.
- Proposed fix:
  - Read `artifact_path` opportunistically (`read_json(...).ok()`). If `!status.success()`, extract `error` from the artifact when present, otherwise return `CoreError::new(ErrorCode::JobFailed, format!("Helper exited with {status}"))` with bounded `diagnostics` attached.

### 8. `cancel_job` vs `apply_artifact` race allows `cancel_job` to report success after mutation landed
- Files:
  - `crates/cliptit-core/src/jobs.rs:131-173,209-214,263-277`
- Reproduction:
  1. Worker thread completes `apply_artifact` (releasing `self.lock()` at line 173), before acquiring `self.lock()` in `finish_job` (line 271).
  2. Caller invokes `cancel_job(id)`: `state.controls` still contains `id`, so `cancel_job` returns `Ok({"cancellation_requested": true})`.
  3. `finish_job` then marks the job `Succeeded` while the mutated project stays applied.
  4. Also, `jobs.rs:235-237` transitions `Queued -> Running` without incrementing `state.revision`, so revision-based pollers miss the state transition.
- Proposed fix:
  - Apply the artifact, remove `id` from `state.controls`, and mark the job `Succeeded` in one critical section under `self.lock()`. Increment `state.revision` on `Queued -> Running`.

### 9. Transcript search seeks to the wrong word on multi-word queries and misses repeated mentions in 30s chunks
- Files:
  - `crates/cliptit-core/src/engine.rs:418-427`
- Reproduction:
  1. Load a transcript containing a 30-second chunk span (default `chunk_ms = 30000` from `cliptit_helper.py:656`): `"The bridge is not the final boss. Wait, the duck is the final boss."`
  2. Search for `"the duck"`.
  3. `engine.rs:421-422` splits off only `first = "the"` and finds the first word whose lowercase text `.contains("the")` (`"The"` at word 0, or even `"there"`/`"other"`), jumping tens of seconds away from `"the duck"`. Subsequent matches within the same 30s span are never returned.
- Proposed fix:
  - Match the full token sequence (or substring offset mapped through word offsets) against `span.words` rather than matching only the first whitespace token with `.contains()`, and emit hits per matched phrase occurrence or map the exact match offset in `span.text` to the corresponding word index.

### 10. Real 30-second transcript spans are clipped to 84px in the UI, hiding most words
- Files:
  - `crates/cliptit-studio/src/ui/sources.rs:98-159`
  - `helpers/cliptit_helper.py:656,753`
- Reproduction:
  1. Import a real transcript produced by `cliptit_helper.py` (`chunk_ms = 30000`, typically 60-100 words per span).
  2. `sources.rs:100,141,150` fixes every transcript row to `h(84.0)` with `.clip_soft(0.0)` inside a 300-330px panel. Only ~2-3 lines (~15-20 words) are visible; the rest of each 30-second span is clipped and unreachable by click.
- Proposed fix:
  - Split long chunk transcripts into sentence/pause-bounded spans (preserving exact model word timestamps) in the helper or display layer, and/or size transcript rows dynamically instead of clipping at a fixed 84px.

### 11. Real Twitch/YouTube chat displays opaque author IDs instead of usernames, and search results hide authors and go stale
- Files:
  - `crates/cliptit-studio/src/ui/sources.rs:51-77,214`
  - `crates/cliptit-studio/src/ui.rs:214-219,254-269`
- Reproduction:
  1. Import replay chat from `cliptit_helper.py:448-451`, which sets `author = author_id` (e.g. YouTube `UC...` channel ID or numeric Twitch user ID) and `author_name = DisplayName`.
  2. `sources.rs:214` renders `message.author` instead of `message.author_name.as_deref().unwrap_or(&message.author)`, unlike `engine.rs:414`.
  3. Search results (`sources.rs:51-77`) never display `result["author"]`.
  4. `ui.rs:254-258` caches search results by `(source_filter, search.text, project.id)`. Changing `chat_delay_ms`, finishing a `transcribe`/`download_chat` job on the same `project.id`, or importing an artifact leaves search results and click-to-seek timestamps stale. Similarly, `ui.rs:214` fails to reset UI state if a project is reloaded with the same `project.id`.
- Proposed fix:
  - Render `message.author_name.as_deref().unwrap_or(&message.author)` in chat rows and show `author` on chat search hits.
  - Key search invalidation on `(source_filter, search.text, project.id, chat_delay_ms, content_revision)` (or `snapshot.revision` once transport sync stops bumping revision) and track project generation in `Snapshot` to reset UI state on any project replacement.

### 12. Per-frame O(N) timeline recomputation and GPU shape explosion on multi-hour VODs
- Files:
  - `crates/cliptit-studio/src/ui/timeline.rs:190-285`
  - `crates/cliptit-studio/src/ui.rs:286-299`
  - `crates/cliptit-core/src/api.rs:90`
  - `crates/cliptit-core/src/persistence.rs:78`
- Reproduction:
  1. Load a 4-hour VOD (`14_400_000 ms`) with 100k chat messages, 144k waveform peaks, and 60k YAMNet classification bands (note `cliptit_helper.py:817` emits an `"Unknown"` band for every 480ms hop with no detection, guaranteeing >= 30k bands).
  2. Zoom to a 30s window (`span = 30_000`, `bucket_ms = 1_000`) and play at 30 fps.
  3. Every rendered frame, `timeline.rs:245` runs `chat_buckets()` over the entire 4-hour VOD, allocating 14,400 `HashSet<&str>`s and hashing all 100k messages 30 times/second; `timeline.rs:210` linearly scans all 144k waveform peaks; `timeline.rs:190` adds tens of thousands of overlapping classification rects (including gray `"Unknown"` bars) into one `Shape`; `ui.rs:286-299` linearly reverse-scans all 100k chat messages on every poll.
  4. On HTTP `GET /state`, `api.rs:90` clones `Snapshot` and builds a full `serde_json::Value` DOM directly on the single-threaded Tokio reactor (blocking `/health` and shutdown) instead of using `spawn_blocking` and direct streaming serialization. `Project::load` (`persistence.rs:78`) similarly materializes an intermediate `serde_json::Value` DOM up to 256 MiB before deserializing `Project`.
- Proposed fix:
  - Cache chat buckets by `(generation, bucket_ms, chat_delay_ms)` or compute buckets only for the visible `[start, end)` window using binary search (`partition_point`) on sorted `project.chat`.
  - Binary search `peaks` by `start_ms`/`end_ms`, select the waveform level with `.max_by_key(|l| l.bucket_ms)` (not `.last()`, since `Project::validate` does not enforce sorted `waveform_levels`), skip `"Unknown"` bands or bucket/merge classification bands to screen pixel columns, and use `partition_point` for follow-playhead lookups.
  - Run `GET /state` serialization in `spawn_blocking` and deserialize `Project::load` directly via `serde_json::from_slice`.

### 13. Settings save failure causes infinite retry loop and rapid API start/stop thrashing; startup crashes if configured API port is busy
- Files:
  - `crates/cliptit-studio/src/ui.rs:270-283`
  - `crates/cliptit-studio/src/main.rs:51-60,79-83`
- Reproduction:
  1. Launch with a read-only `--settings` path, open Settings, and toggle "Start the API at every launch".
  2. `settings.save()` fails so `s.saved_settings` is never updated. Every 120ms (or 33ms during playback), `ui.rs:270` retries disk writes forever, overwrites `s.error`, and re-triggers `toggle_api()` whenever the user tries to stop the session API button.
  3. If `settings.json` has `scripting_api_enabled: true` with a fixed `scripting_api_port` already in use (e.g., second app instance), `main.rs:55` exits with error before opening the GUI, preventing the user from changing settings in the app.
  4. In `--headless` mode, `update_settings` / `set_follow` / `set_chat_delay` via API never persist to `settings_path`, diverging from GUI mode.
- Proposed fix:
  - Track the last attempted settings snapshot separately from persisted state so failed saves surface once instead of retrying every poll, and only toggle the server when `scripting_api_enabled` actually changes.
  - In GUI mode, if auto-starting the API from saved settings fails (e.g., `AddrInUse`), open the window and surface the error banner instead of crashing before launch.
  - Use `cliptit_core::default_settings_path()` in `main.rs` instead of a duplicate helper that falls back to `"."`.

## Medium

### 14. API/UI parity gaps: zoom, selection, markers, settings, and helper parameters
- Files:
  - `crates/cliptit-studio/src/ui/timeline.rs:7-18,128,134`
  - `crates/cliptit-studio/src/ui.rs:178-193,354-360`
  - `crates/cliptit-studio/src/ui/workspace.rs:183`
  - `crates/cliptit-studio/src/ui/dialogs.rs:131-132,155-188`
  - `crates/cliptit-core/src/jobs.rs:35-46,58,61-63`
- Reproduction:
  1. UI zoom (`timeline.rs:7-18`) bypasses `Command::Zoom`, uses inverted factors (`0.5` = zoom in vs core `2.0` = zoom in), and clamps to `1000ms` (whereas core allows `1ms`, so pressing `+` when zoomed to `<1000ms` via API actually zooms out).
  2. `Command::SelectRange` / `ClearSelection` and `Snapshot.selection` are never rendered or dispatched by the UI; instead UI keeps private `State.marker_in`. Pressing `I` then scrubbing earlier and pressing `O` silently creates a 1ms marker `[in, in + 1)` instead of `[now, in)` or an error.
  3. Inspector truncates markers with `.take(6)` (`workspace.rs:183`) even though the container scrolls; markers 7+ cannot be viewed or deleted in the UI, and `UpdateMarker` has no UI control.
  4. `JobRequest` (`#[serde(deny_unknown_fields)]`) omits `threshold`, `revision`, `device`, and `transcript_mode` supported by `cliptit_helper.py`. `jobs.rs:58` rejects `music.youtube.com` while `cliptit_helper.py:188` accepts it. `jobs.rs:61-63` does not canonicalize relative `input_path`/`model_path`, causing Python (`Path.is_absolute()`) to reject them after spawning.
  5. `dialogs.rs` keeps stale `s.input` text when switching actions (pressing `Cmd+S` after downloading a VOD leaves the `https://...` URL in the Save Project path field) and exposes no `model_path` input for `Audio classes` (YAMNet) or offline-only toggle.
- Proposed fix:
  - Route UI zoom through `Command::Zoom` (`factor: 2.0` / `0.5`).
  - Render `Snapshot.selection` on the timeline and use `SelectRange` / `ClearSelection` for In/Out ranges; normalize `min(in, now)..max(in, now)` and require `end > start`.
  - Remove `.take(6)` from the scrollable inspector marker list.
  - Add `threshold`, `revision`, `device`, and `transcript_mode` to `JobRequest`, align host allowlists, and canonicalize local paths in `start_job`.
  - Reset or track per-action dialog inputs and prefill `Save project` with `snapshot.project_path`.

### 15. Helper configuration is hardcoded to compile-time path and `python3`, and downloaded VODs are stored in `/tmp`
- Files:
  - `crates/cliptit-core/src/jobs.rs:13-21`
  - `crates/cliptit-studio/src/main.rs:34`
- Reproduction:
  1. Follow `docs/helpers.md` to create `.venv-helpers` for optional dependencies.
  2. `main.rs` never calls `with_helper_config`, and there is no CLI flag, env var, or setting to configure `python_program` or `script_path`. `HelperConfig::default()` always runs `"python3"` from `PATH` and looks for `cliptit_helper.py` at compile-time `CARGO_MANIFEST_DIR/../../helpers/cliptit_helper.py`.
  3. `download_vod` writes downloaded media to `std::env::temp_dir()/cliptit-studio/<pid>/<job_id>/media/source.mkv`. Saving the project stores this ephemeral `/tmp` path in `project.media_path`, which breaks after reboot/temp cleanup.
- Proposed fix:
  - Support configuring helper Python path, script path (falling back to executable-relative lookup), and persistent media/cache directory via `Settings`, CLI flags, or env vars.

### 16. Half-open viewport off-by-one smears out-of-range waveform peaks and chat spikes into visible graphs
- Files:
  - `crates/cliptit-studio/src/ui/timeline.rs:212,257`
- Reproduction:
  1. Zoom the timeline so `start_ms` equals a bucket/peak boundary (e.g., `start_ms = 10000`).
  2. `peak.end_ms >= start` (`timeline.rs:212`) matches `[9500, 10000)` and draws it into pixel column 0 (`right.max(left + 1)`).
  3. `b.end_ms >= start` (`timeline.rs:257`) includes `[0, 10000)` in the visible Y-axis `max`, letting an off-screen spike squash the visible chat graph.
- Proposed fix:
  - Use strict half-open overlap checks: `p.end_ms > start && p.start_ms < end` and `b.end_ms > start && b.start_ms < end`.

### 17. `--command` combined with `--scripting-api` breaks single-JSON stdout discovery, and `--command start_job` exits before the job runs
- Files:
  - `crates/cliptit-studio/src/main.rs:38-60`
  - `crates/cliptit-core/src/engine.rs:245`
- Reproduction:
  1. Run `cliptit-studio --headless --scripting-api --command '{"command":"load_demo"}'`: stdout prints two separate JSON objects (the command output followed by `ApiDiscovery`), breaking callers expecting one discovery JSON line (`cli.rs:17`).
  2. Run `cliptit-studio --project a.json --command '{"command":"start_job","request":{...}}'`: process prints `{"job_id":"..."}` and exits immediately before the worker thread finishes.
  3. `SaveProject` (`engine.rs:245`) updates `state.project_path` without bumping `state.revision`.
- Proposed fix:
  - Reject `--command` + `--scripting-api` together (or clearly define NDJSON framing), disallow or wait on async jobs in one-shot `--command` mode, and increment `state.revision` when `SaveProject` updates `project_path`.

## Low

### 18. Minor edge-case bugs in helper diagnostics, `classify` normalization, `Zoom` u64 precision, and demo provenance flag
- Files:
  - `crates/cliptit-core/src/engine.rs:316-317`
  - `crates/cliptit-core/src/jobs.rs:142,150-166`
  - `helpers/cliptit_helper.py:122-124,724,822`
- Details:
  - `engine.rs:316-317`: for crafted `duration_ms > 2^53`, `(duration as f64) as u64` can round up above `duration`, causing `duration - width` to underflow. Clamp `width` to `1..=duration` in integer arithmetic.
  - `jobs.rs:142`: `fs::canonicalize(data.media_path)` executes while holding `self.lock()`. Move filesystem checks before locking.
  - `jobs.rs:150-166`: merging real analysis artifacts into a demo project leaves `is_demo == true`; merging non-media artifacts ignores `"synthetic": true`.
  - `cliptit_helper.py:724,822`: `classify` and Cohere `transcribe` read raw `f32le` via `np.frombuffer` without checking `isfinite` or clipping to `[-1, 1]` (unlike `waveform`).
  - `cliptit_helper.py:122-124`: `library_diagnostics` reassigns `DIAGNOSTIC_STREAM` and closes `protocol_stream` without acquiring `DIAGNOSTIC_LOCK`.

## Verification Gaps

### Verified broken implementations (confirmed by code inspection and/or local tests)
- All 18 findings above are directly verified in the current Rust/Python source (`helpers` unit tests ran locally: 14/14 pass, confirming existing mock/ffmpeg smoke coverage does not exercise those failure modes).
- Rust `cargo test` was not run during this review to avoid contending on the workspace build lock while the primary agent builds.

### Untested optional model, provider, and native-media paths (not proven broken, lack real integration coverage)
- **Live provider adapters**: `yt-dlp` VOD download and `chat-downloader` replay chat for live YouTube and Twitch URLs are only mocked in `helpers/test_helpers.py`; real upstream responses, rate limits, live-to-VOD transitions, and container formats are untested.
- **ML inference runtimes**: NeMo Parakeet v3 (`nemo_toolkit`), Cohere Transcribe 2 / 2 Nano (pinned `transformers` commit `4d435fb1f99593740a03a76a8a2f66d22edec7ab`), and TensorFlow Hub YAMNet (`google/yamnet/1`) are only verified against minimal Python mocks (`ModelContractTests`). Real API signatures, tensor shapes/dtypes, device placement (`mps`/`cuda`/`cpu`), and timestamp frame quantization have not been run against real weights.
- **Real Rune media playback and headless UI rendering**: `crates/cliptit-studio/src/ui.rs` tests use synthetic demo data with `player = None`; real `Player::file` / `Player::audio` playback, seek settling, EOF handling, and multi-hour VOD frame times have no automated coverage.
- **Multi-hour scaling benchmarks**: No automated test verifies memory usage or frame render latency on realistic 2-6 hour streams (100k+ chat messages, 100k+ waveform peaks, 30k+ YAMNet bands).
