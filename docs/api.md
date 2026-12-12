# Shared core and scripting API

The Rust core owns the project and editor state. The Rune UI and HTTP server call the same `Engine::execute(Command)` dispatcher. The core has no Rune dependency and runs without a display server.

The API is off by default. Start it with `--scripting-api`, enable it in the native UI for the current process, or save `scripting_api_enabled: true` in settings. Use `--headless --scripting-api` to run the command engine without a window. The process prints one JSON discovery record to stdout when it starts the API:

```json
{"api_version":1,"url":"http://127.0.0.1:49152","port":49152,"token":"<process-secret>"}
```

The actual port and token vary. The token has 256 bits of operating system randomness. It remains the same if the API restarts within a process. A new process gets a new token. Project files, settings, state responses, and error responses do not contain this token. Keep the discovery record private.

## HTTP contract

Every route requires `Authorization: Bearer <token>`. This includes health and command discovery. The listener binds only to `127.0.0.1`. The `Host` header must match `127.0.0.1:<actual-port>` exactly. Requests with any `Origin` header are rejected. The server does not enable CORS.

| Method | Path | Result |
| --- | --- | --- |
| GET | `/health` | API version and health status |
| GET | `/commands` | All command names, descriptions, and JSON examples |
| GET | `/state` | Complete `Snapshot`, including project arrays |
| GET | `/status` | `EngineStatus`, without project arrays |
| POST | `/command` | Execute one command |
| POST | `/commands` | Alias for `/command` |

Use discovery as the authority for supported command fields. JSON uses `snake_case` names and a `command` tag. Unknown command fields are rejected.

CLI `--command` is a separate batch mode and cannot be combined with `--scripting-api`. It prints one command result and exits. Add `--wait` for a batch `start_job`. In server mode, send commands over HTTP after reading the discovery line.

```sh
curl -H "Authorization: Bearer $CLIPTIT_TOKEN" "$CLIPTIT_URL/commands"
curl -H "Authorization: Bearer $CLIPTIT_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"command":"seek","position_ms":340200}' "$CLIPTIT_URL/command"
```

Successful responses have this shape:

```json
{"ok":true,"result":{"transport":{"position_ms":340200,"playing":false,"rate":1.0,"seek_revision":1}}}
```

The example omits other editor status fields. Errors use a stable core code and a message. Helper failures also keep the upstream error object in `details`.

```json
{"ok":false,"error":{"code":"validation","message":"position_ms exceeds the source duration"}}
```

HTTP status codes are 400 for invalid input, 401 for failed authentication, 403 for rejected origins or hosts, 404 for unknown routes or IDs, 409 for stale source results, 413 for large requests, and 500 for IO or helper failures. Responses set `Cache-Control: no-store` and `X-Content-Type-Options: nosniff`.

Request bodies are limited to 1048576 bytes. Reading a body has a two-second deadline. Use a file-based import command for a large project or helper artifact. Project and artifact files are limited to 256 MiB. The API has its own runtime thread. Stopping it bounds graceful connection shutdown to 500 ms and runtime worker shutdown to another 500 ms. A command already running in a blocking file worker can finish after the listener stops. Stopping the API does not cancel media jobs.

## Commands

| Area | Commands |
| --- | --- |
| State | `get_state`, `get_status`, `get_commands`, `check_setup` |
| Dependencies | `install_dependencies` |
| Project | `new_project`, `load_demo`, `load_project`, `save_project`, `import_project` |
| Source | `import_media`, `import_artifact`, `start_job`, `cancel_job` |
| Transport | `seek`, `sync_position`, `set_transport_clock`, `play`, `play_range`, `pause`, `toggle_play`, `set_rate`, `set_frame_rate`, `step_frames` |
| Timeline | `set_zoom`, `zoom`, `set_in`, `set_out`, `select_range`, `clear_selection`, `save_selection` |
| Clip editor | `open_editor`, `editor`, `delete_edited_clip` |
| Markers | `add_marker`, `update_marker`, `delete_marker` |
| Search | `search`, `chat_analytics` |
| Settings | `set_chat_delay`, `set_follow`, `save_subtitle_preset`, `update_settings`, `load_settings`, `save_settings` |
| Recovery | `list_recovery`, `recover_project`, `discard_recovery`, `checkpoint_recovery` |

Status and snapshots report `dirty` and `recovery`. Commands that replace the project refuse unsaved changes or running jobs with a `conflict` error whose `details.reason` is `unsaved_work`. Save first, or repeat the command with `"discard_unsaved": true` (inside `request` for `start_job`). See [project safety and crash recovery](recovery.md).

`install_dependencies` requires an explicit `feature`: `tools`, `python`, `downloads`, `yamnet`, `parakeet`, or `cohere`. For example, `{"command":"install_dependencies","feature":"downloads"}` installs the download packages in the managed Python 3.12 environment. The command blocks until installation ends and returns a refreshed setup report with an `install` summary. It refuses concurrent installs and running media jobs. It does not download model weights. See [local setup](setup.md) for prerequisites and manual steps.

Transport, viewport, selection, settings, and marker update/delete commands return `EngineStatus`. Project replacement commands return a full `Snapshot`. `add_marker` and `save_selection` return the new marker with its stable ID.

### Markers

The UI calls range markers clips and point markers bookmarks. Send these commands one at a time to collect a clip.

```json
{"command":"seek","position_ms":42000}
{"command":"set_in"}
{"command":"seek","position_ms":45250}
{"command":"set_out"}
{"command":"play_range","start_ms":42000,"end_ms":45250}
{"command":"save_selection","expected_selection":{"start_ms":42000,"end_ms":45250}}
```

- `set_in` records the playhead in `pending_in_ms` and clears any completed selection. `set_out` uses the playhead as the other endpoint and orders the two times. Equal endpoints return a validation error and keep In. A subsequent `set_out` adjusts the range from its start.
- `select_range` sets a complete range. `clear_selection` clears both pending and complete ranges. Only `save_selection` writes the selection into the project. It adds a range marker and clears the selection in one operation. Optional `expected_selection` rejects a changed range.
- `play_range` starts a one-time preview at 1x. It leaves the selection intact. Both clocks stop at `transport.preview_end_ms` and advance `seek_revision` to reject late decoder samples. A seek, pause, frame step, reverse playback, or source change cancels the stop point. `play_range` and `save_selection` accept the same optional `expected_generation` as marker commands.

A source marker dialog can pass the `in_revision` it captured at In as `consume_in_revision` on `add_marker`. The command clears only that pending In, and only when it is one of the marker endpoints. Omit the field to keep In. This also protects an In that another client set at the same timestamp.

A marker is a point when `start_ms == end_ms` and a range otherwise. New `label` input is optional text (default empty, at most 500 characters, no control characters). Existing version-1 labels remain readable and can be resaved; updates that omit `label` preserve them. `color` is optional `#RRGGBB` and is stored uppercase. Markers without a color use the default amber. Marker commands accept optional `expected_generation`, checked under the core lock against `project_generation` from the state or status response. A mismatch returns `conflict` without changing a reloaded project.

```json
{"command":"add_marker","start_ms":42000}
{"command":"add_marker","start_ms":42000,"end_ms":48000,"label":"Duck reveal","color":"#71DED5"}
{"command":"update_marker","id":"marker-id","label":"Laugh","color":null}
```

`update_marker` changes only the fields it receives. `start_ms` alone moves the marker and keeps its length. `"color": null` clears the color. The earlier form with `start_ms`, `end_ms`, and `label` still works. Save and artifact import commands return their path. `start_job` returns `job_id`; job state is available in snapshots and status responses.

`seek` advances `transport.seek_revision`. `sync_position` applies a decoded media position without a new seek request. Send its optional `seek_revision` field with the revision captured by the media player. A stale decoder update returns `conflict` and cannot overwrite a newer seek. Headless playback uses elapsed monotonic time, applies the selected rate, and stops at the source duration. The UI sets `set_transport_clock` with `external: true` when a media player attaches. In this mode, only decoder updates advance the position. This keeps buffering from advancing the editor clock. Detaching the player restores the internal clock. Playback rate magnitudes are limited to 0.1 through 8.0. A negative rate plays in reverse on the internal clock and stops at zero; `play` at zero with a negative rate stays paused. The UI switches to the internal clock for reverse playback and moves the decoder with exact seeks. `set_frame_rate` stores the decoder frame rate (1 to 1000 fps, or `null`) in `transport.frame_rate`. `step_frames` pauses and moves to the first integer millisecond of the frame `frames` away, clamped to the first and last frames. On a media source the engine reads the actual video packet timestamps of a bounded window near the playhead with the local ffprobe, so variable frame rate media steps between real frames. Source time counts from the container `start_time`, the same origin as the player and transcript. When the window is not cached yet, the command returns at once with `transport.frame_step_pending` set to the frames still to move; the playhead moves when the scan finishes. A scan trusts its window only up to the decode timestamp of the last packet it read, so B-frames that arrive after a later packet are still counted; it reads further, within a bounded limit, until that timestamp passes the window end. More `step_frames` calls during the scan add to the pending count. When they add up to zero, the playhead moves at once to the frame that the scan has reached and no delayed move remains: `frame_step_pending` is zero only when no step waits. `seek`, `play`, and a source change cancel a pending step. Each step compares the media file length, modification time, and inode with the cached frame times; a file replaced at the same path drops the cache and a scan of the old file, and a waiting step whose file changes during its scan is canceled. `transport.frame_step_timing` reports `decoded` or `nominal` for the last completed step. Without ffprobe, without a video stream, or without media, steps use the nominal `frame_rate` (30 fps when unknown) and report `nominal`. A zoom factor above one narrows the viewport around the anchor.

### Clip editor

Open a range marker. The editor pauses the source transport and starts its own sequence clock at zero. Opening an untouched clip does not change the project. Use `get_state` to read the active `sequence` and segment IDs. Both state and status include `editor` with the marker ID, version, playhead, duration, playing flag, signed rate, pending_in_ms, selection and undo/redo availability. These fields are null when closed.

Send each example separately. Replace IDs and version values with those returned by your session.

```json
{"command":"open_editor","marker_id":"demo-marker-duck"}
{"command":"get_state"}
{"command":"editor","action":{"op":"seek","position_ms":3000}}
{"command":"editor","expected_version":1,"action":{"op":"apply","action":{"op":"split","id":"segment-id","at_ms":3000}}}
{"command":"editor","action":{"op":"apply","action":{"op":"set_track","track":1,"volume":0.5}}}
{"command":"editor","action":{"op":"apply","action":{"op":"set_key","id":"segment-id","parameter":"zoom","offset_ms":500,"value":1.5}}}
{"command":"editor","action":{"op":"play"}}
{"command":"editor","action":{"op":"pause"}}
{"command":"editor","action":{"op":"set_rate","rate":-2.0}}
{"command":"editor","action":{"op":"step_frame","direction":1}}
{"command":"editor","action":{"op":"seek","position_ms":500}}
{"command":"editor","action":{"op":"set_in"}}
{"command":"editor","action":{"op":"seek","position_ms":2500}}
{"command":"editor","action":{"op":"set_out"}}
{"command":"editor","action":{"op":"save_moment","start_ms":500,"end_ms":2500,"label":"Reaction"}}
{"command":"editor","action":{"op":"clear_selection"}}
{"command":"editor","action":{"op":"undo"}}
{"command":"editor","action":{"op":"redo"}}
{"command":"editor","action":{"op":"close"}}
```

A native preview host sends `attach_preview` once per session. On forward play it waits for the first decoder advance, then sends `preview_ready` with the `play_id` from `editor.waiting_for_preview`. The clock starts automatically after 1.2 seconds if no frame arrives. A late signal cannot restart a paused or replaced sequence. Headless clients do not need these commands.

Editor transport uses sequence milliseconds. `set_rate` accepts magnitudes from 0.1 to 8 in either direction. `step_frame` takes a direction of -1 or 1. It pauses and uses the same frame index as the source timeline, with the nearest visible cut as a limit. A gap uses nominal timing. The source playhead stays in place.

`set_in`, `set_out` and `clear_selection` change the session only. Send the selection bounds to `save_moment` to create an independent sequence with all intersecting tracks and interpolated keyframes. The marker bounds span its source media. Equal bounds add a source bookmark on the top visible segment. A gap has no source picture to bookmark. Saving clears the selection. A dialog can pass the original `editor.selection_revision` as `selection_revision` to preserve any newer selection. The new Moment belongs to the project and stays separate from the open sequence's undo history.

Use `expected_generation` on open and `expected_version` on editor commands to reject stale actions. Each open, edit, undo and redo changes the editor version. Seeking and editing pause sequence playback. Forward play at the end restarts at zero. Reverse play stops at zero. Closing leaves edits in the project and clears session history. An edit that would exceed the project file limit returns `request_too_large` and preserves the sequence and undo history. Save the project to write them to disk.

| Apply operation | Fields | Effect |
| --- | --- | --- |
| `insert` | `track, at_ms, start_ms, end_ms` | Place a half-open source range at sequence time |
| `split` | `id, at_ms` | Cut at sequence time and preserve the keyframe curves |
| `move` | `id, track, at_ms` | Move to a free position |
| `swap` | `id, right` | Exchange neighbors on one track |
| `delete` | `id, ripple` | Optionally close the gap on that track |
| `set_track` | `track, volume` | Set the track gain |
| `set_value` | `id, parameter, value` | Set a constant and remove that parameter's keys |
| `set_key` | `id, parameter, offset_ms, value` | Insert or replace a key |
| `remove_key` | `id, parameter, offset_ms` | Remove one key |

Track indices 0 through 2 map to T1 through T3. A segment cannot overlap another on the same track. Parameters are `zoom` (1 through 4) and `volume` (0 through 1). Track gain multiplies segment gain. Key offsets run from zero through segment duration inclusive. Values interpolate linearly and hold outside the first and last keys. Each operation validates the entire result before replacing the sequence.

An open or edited clip keeps its original source bounds. Labels and colors remain editable. To remove a clip that has edits, close it and send `delete_edited_clip` with `id` and `expected_project_revision` from the latest state. The operation removes the marker and its sequence together.

### Subtitle track

Use `editor` with `op: "subtitles"`. Pass the current `editor.version` as `expected_version` on each command. Read `sequence.subtitles.cues` and `sequence.subtitles.style` with `get_state`. A missing `subtitles` property means no cues and the default Comic gold style. Version, save, undo and redo work as for segment edits. Each example assumes a fresh read of version 42. Replace 42 with the current version from `get_state` and refresh it after each edit.

```json
{"command":"editor","expected_version":42,"action":{"op":"subtitles","action":{"op":"generate","track":0,"max_words":7,"pause_ms":500,"keep_punctuation":false}}}
{"command":"editor","expected_version":42,"action":{"op":"subtitles","action":{"op":"merge","id":"cue-id","next":true}}}
{"command":"editor","expected_version":42,"action":{"op":"subtitles","action":{"op":"split","id":"cue-id","after_word":3}}}
{"command":"editor","expected_version":42,"action":{"op":"subtitles","action":{"op":"move_boundary","id":"left-id","next_id":"right-id","after_word":3}}}
{"command":"editor","expected_version":42,"action":{"op":"subtitles","action":{"op":"add","text":"Hello chat!","start_ms":100,"end_ms":1200}}}
{"command":"editor","expected_version":42,"action":{"op":"subtitles","action":{"op":"update","id":"cue-id","text":"Hello!","start_ms":150,"end_ms":1050}}}
{"command":"editor","expected_version":42,"action":{"op":"subtitles","action":{"op":"delete","id":"cue-id"}}}
{"command":"editor","expected_version":42,"action":{"op":"subtitles","action":{"op":"set_style","style":{"font":"Bangers","size":112,"fill":"#FFE100","inner_color":"#000000","inner_px":12,"outer_color":"#FFFFFF","outer_px":7,"shadow_color":"#000000","shadow_px":7,"bottom":9,"uppercase":true}}}}
```

Generation replaces the subtitles and keeps their style. A comma or period at the end of a word starts a new cue at the next available word boundary. The optional `keep_punctuation` flag defaults to false. Set it to true to retain those marks. Internal punctuation such as decimal points stays in the text. Choose the dialogue track (0 to 2), maximum words (1 to 50) and pause in ms (0 to 60000, zero disables pause breaks). If overlapping words or identical starts cannot fit within the word limit, generation returns a validation error and keeps the previous cues. Increase the word limit to keep those words together. The engine maps words by midpoint through the cuts and repeated segments of that track. It estimates timing from character counts for untimed passages. It leaves the transcript intact. Silence on the selected track returns an error and keeps all existing cues.

Use `move_boundary` with the IDs of two consecutive cues in timeline order. Count `after_word` from the start of the left cue across both cues. The next word starts the right cue. Both sides must keep at least one word. A move preserves the IDs, outer bounds and word timings. It rejects cuts through overlapping words. Undo restores both cues in one step.

Each cue has an ID, text, timed words and a half-open sequence range in integer ms. Cues cannot overlap. Use `next: false` to merge with the previous cue. The merged cue keeps the requested ID. Split after a count of words starting at 1. A timing or text edit can redistribute the cue's word times if the old times no longer fit. A shorter program clips the subtitle lane at the new end. Saving a Moment copies the intersecting cues into its time range.

The style applies to the entire lane. Use a font family name of 1 to 128 characters. The preview supports the bundled fonts (`Bangers`, `Lilita One` and `IBM Plex Sans`) and installed families. If the family is unavailable, the preview uses IBM Plex Sans and keeps the original name in the project. Use #RRGGBB colors. Sizes use pixels at 1080p. Font size is 24 to 180, each outline is 0 to 24 and shadow offset is 0 to 30. Zero turns off that effect. Bottom margin is 0 to 80 percent of picture height.

### Search and chat analytics

```json
{"command":"search","query":"duck","source":"all","limit":100,"offset":0}
```

Search sources are `all`, `chat`, and `transcript`. Search is case-insensitive and returns exact source text. Transcript results seek to the first matching model word when word timing is available. The matcher scans up to 256 bytes of context per token. After a missing token it requires a word boundary before using another timestamp. Unaligned results use the original span start. Results are ordered by source time, then stable ID. The default page size is 100 and the maximum is 1000. An empty query returns no hits. The response contains `query`, `total`, `offset`, `limit`, and `hits`.

```json
{"command":"chat_analytics","bucket_ms":10000}
```

Each bucket contains `start_ms`, `end_ms`, `message_count`, and `unique_authors`. Author counts use `author_id` when available, then `author`. They are raw counts, not model scores. Buckets use half-open ranges. A message at a bucket end belongs to the next bucket. The final bucket ends at the source duration. Requests are limited to 1000000 buckets.

`set_chat_delay` takes signed integer `delay_ms`. Displayed chat, search, and analytics use the same offset. Shifted times clamp to the first or last source millisecond. Original chat timestamps remain unchanged in the project.

### Source and helper jobs

`import_media` requires a local file and an explicit positive `duration_ms`. It validates the file path but does not probe or infer its duration. For real media metadata, use an explicit `probe_media` job:

```json
{"command":"start_job","request":{"operation":"probe_media","input_path":"/absolute/source.mp4"}}
```

Other operations are `download_vod`, `download_chat`, `waveform`, `transcribe`, and `classify`. Downloads require a supported YouTube or Twitch URL and never receive the active media path. Local operations use `input_path`, or the active media path when the field is absent. Complete media import or acquisition before starting chat or analysis jobs. These jobs require a positive active source duration. The engine passes that duration to the helper so chat after the source end can be filtered. Replacing the project or media cancels existing jobs, so it requires `discard_unsaved` while jobs run. It also changes the source generation, so a late result cannot apply to the replacement.

```json
{"command":"start_job","request":{"operation":"waveform","bucket_ms":100}}
```

```json
{"command":"start_job","request":{"operation":"transcribe","model":"parakeet-v3","model_path":"/absolute/model.gguf","language":"auto","chunk_ms":30000}}
```

GGUF transcription uses the native `cliptit-asr` binary beside the application. A model path counts as GGUF by its `.gguf` extension or by the `GGUF` file header, so an extensionless Hugging Face blob behind a snapshot link also runs natively. It does not silently fall back if that binary is missing. Other model formats use the Python helper. Model downloads require an explicit `allow_model_download: true` request. All helper programs receive argument arrays. No command text is passed through a shell.

Inference requests can also set `threshold` (YAMNet confidence from 0 to 1), `revision`, `device`, and `transcript_mode` (`verbatim` or `clean` for the Python Cohere adapter). Native GGUF accepts `device` as `auto`, `cpu`, or `gpu`; it rejects `transcript_mode` because that control is not exposed by this adapter. Relative local paths become absolute before the helper starts. Existing paths resolve symbolic links. Failed files are reported by the selected adapter.

Environment variables `CLIPTIT_PYTHON`, `CLIPTIT_HELPER`, `CLIPTIT_ASR`, and `CLIPTIT_JOB_DIR` select installed helpers and persistent job storage. The default storage is beside the application settings, not an OS temporary directory.

Jobs run outside the engine lock. The engine writes a versioned request in an application-owned job directory, starts the selected helper, and applies a successful result and terminal job state as one validated mutation. A cancellation acknowledged before that commit prevents the result from applying. Cancellation after completion returns `not_found`. A source ID and generation fence prevent late results from changing a replaced project. Job states are `queued`, `running`, `succeeded`, `failed`, `cancelled`, and `stale`. Diagnostics are bounded to 32 KiB. Failed helper errors retain the provider code, message, and details.

`get_status` and `get_state` include live `job.progress` records:

```json
{"phase":"transcribe","processed_ms":30000,"duration_ms":90000,"messages":null,"chunks_processed":1}
```

The record is null before the helper starts. `processed_ms` is measured source
time, not elapsed wall time. A null value means indeterminate work. Model
loading reports `phase: "load_model"` with null times. No percentage is
estimated. Progress and diagnostic changes advance `revision` at most once
per 250 ms while running, plus job transitions and the terminal flush. They
do not advance `project_revision`. Cancellation and source replacement fence
live updates as well as artifact application.

Successful replay jobs retain `chat_result`: availability, imported message
count, counts for missing source times, duplicates and messages outside the
source, the retrieval limit flag, and `existing_chat_preserved`. Provider metadata
includes `provider`, `provider_messages`, `ignored_provider_actions`, `stop_reason`,
`limit_reached`, and `adapter`. Empty chat
artifacts keep existing chat and leave `project_revision` unchanged.
`import_artifact` also returns `chat_result` for a chat artifact. Provider
failures retain their error details and keep existing chat.

```json
{"command":"cancel_job","id":"<job-id>"}
```

On Unix, cancellation sends SIGTERM so the helper can stop its child processes. It allows a two-second grace period before force termination. Application exit calls `Engine::shutdown_jobs()`, which cancels all jobs, blocks new jobs, and waits up to three seconds. API shutdown alone leaves jobs running. Downloaded media stays in the application support jobs directory unless a caller supplies another durable `HelperConfig.work_dir`.

`import_artifact` loads the same artifact protocol directly. It requires a version 1 envelope with `kind`, the active `source_id`, and `data`. Supported kinds are `media`, `chat`, `transcript`, `waveform`, and `classifications`. Invalid or stale artifacts leave the project unchanged. See [helper protocol](helpers.md) for tool prerequisites and the complete payload contract.

## Project format and settings

Version 1 project files contain the source ID, title, integer `duration_ms`, optional local media path, demo flag, chat, transcript spans and original words, waveform peaks and resolutions, overlapping classification bands, provenance, markers, and an optional `sequences` map keyed by range marker ID. Older builds reject files with this extra field. Source ranges are half-open `[start_ms, end_ms)`. A marker with `start_ms == end_ms` is a point. Marker `label` and `color` are optional, so earlier project files load unchanged. Loads reject unsupported versions, duplicate IDs, out-of-range or non-monotonic start timestamps, malformed peaks, and non-finite confidence. Overlapping model words and zero-width subwords are preserved without timestamp changes. A failed load leaves the active project intact. Saves write a temporary file, synchronize it, then rename it.

`Settings::load` returns defaults if the file is absent. Partial settings use defaults for missing fields. Defaults are:

```json
{"scripting_api_enabled":false,"scripting_api_port":0,"follow_playhead":true,"chat_delay_ms":0}
```

Use `save_subtitle_preset` with a `name` and the same `style` object as `set_style` to add a preset without editing a clip. Names must be unique regardless of case and contain 1 to 64 characters. The names `Comic gold`, `Blue pop` and `Custom` are reserved. Use trimmed names without control characters for both presets and fonts.

Read saved presets from `get_status` under `settings.subtitle_presets`. This array of `{name, style}` objects is omitted when empty. Apply a preset with `set_style`. The `update_settings` command replaces all preferences, so include existing presets to keep them.

Settings changes affect the shared preferences. The application owns listener startup and shutdown. Saving API enablement does not itself start a listener inside the core.

## Rust integration

```rust
let engine = cliptit_core::Engine::new(cliptit_core::Project::default());
let server = cliptit_core::ApiServer::start(engine.clone(), 0)?;
let discovery = server.discovery();
let result = engine.execute_json(serde_json::json!({"command":"get_status"}))?;
```

Use `Engine::try_new` for untrusted in-memory projects. `Engine::new` requires a valid project and panics if that contract is broken. `Project::load` validates files before construction. `Engine::with_settings` applies startup preferences. `Engine::with_helper_config` selects installed helper paths and durable job storage.

`Engine::status` returns cheap editor metadata without cloning the project arrays. `revision` changes on editor commands and job transitions. `project_revision` changes only when project data changes. `source_revision` changes when the source or its analysis changes. Marker edits keep this value. Rust hosts can use `Engine::refresh_snapshot` to update a snapshot from the same engine without copying source arrays after marker edits. This keeps playback polling cheap on long sources. Call `shutdown_jobs` when the application exits. Dropping `ApiServer`, or calling its idempotent `shutdown`, stops the listener.

The built-in 12-minute demo marks all content, waveform values, timestamps, and class scores as synthetic. The duck boss reveal begins near 340200 ms. Demo scores are not model inference.

ELI5 TL;DR: The UI and scripts control one shared project. Every time value points to the original recording. Scripts need a secret token. Invalid files cannot replace a working project. The demo uses clearly marked pretend data.

Dependency installation continues if its API client disconnects. The native
Cancel control applies to installs started in that window; API installs stop
when they finish or the application shuts down. Only one install runs at a time.

Dependency installation reports `install.status` separately from
`setup_check.status`. A completed install can return a failed or cancelled
setup check with an empty `features` object; run `check_setup` again before
using dependency readiness. A job prepared before the selected helper changed
returns Conflict at registration and can be retried with the new environment.
