<img src="assets/icon.svg" width="64" height="64" alt="">

# CliptIt Studio

A native Rust workspace for VTuber clippers. Review a VOD, its chat, timed words, and audio evidence on one source timeline. Control the same editor through an authenticated local API.

![Native workspace with synthetic demo data](assets/workspace.png)

## Run

Install Rust through rustup. The repository pins Rust 1.100.1. Native transcription also needs CMake and a C/C++ toolchain. Use Python 3.12 for the optional media/model environment, with FFmpeg and ffprobe on PATH.

```sh
cargo build --workspace
cargo run -p cliptit-studio -- --demo
```

The demo contains clearly labeled synthetic chat, transcript, waveform, and event data. It starts near the duck boss reveal. It does not contain a video recording or run a model.

Run without `--demo` for an empty workspace. Use **Import source**, choose **Local media**, and enter a recording path. MKV, WebM, and other incompatible video formats get a durable H.264/AAC playback proxy; the original recording stays unchanged. Compatible MP4 files load directly. After the import job completes, generate a waveform, import replay chat, transcribe, or classify audio. Save the project through the same dialog.

The app does not install Python packages or model weights at startup. The core, UI, API, project files, native GGUF adapter, and waveform workflow are implemented. Short local runs with real Parakeet, Cohere, and YAMNet weights passed. Live platform acquisition and long-source model behavior still need separate verification.

## Workspace

Use **All** to read speech and chat side by side. **Transcript** and **Chat** work with or without a search. Click a word, message, or search result to seek to its source time and return keyboard control to the timeline. Scrolling pauses follow mode. **Resume** returns to the playhead.

To collect a clip, press **I** at one end and **O** at the other. The amber band shows the selection. The earlier time becomes In, even if you marked it second. Press **O** again to adjust the range from that earlier time. **Preview** starts at 1x and stops at the later endpoint. Press **Enter** or click **Add clip** to keep it in **Moments**. This replaces the previous shortcut where O saved a range immediately.

**Moments** lists clips and point bookmarks separately in source order. Click a name or time to seek, or use **Label** on a clip and **Edit** on a bookmark to change the text and color. Save the project to keep these markers. Clips refer to the original VOD. They do not create new video files.

The source timeline shows markers, video thumbnails, a waveform, labeled audio events, chat activity, and search hits. Zoom and the navigator share one viewport.

Activity means messages per bucket. Search hits cover the full query and follow the chat offset and transcript word times. Audio events show class labels, confidence, and data provenance. Demo events are labeled as synthetic data. Video thumbnails use local FFmpeg extraction and show an unavailable state when no video can be read.

Both timelines use the same transport and marker keys. The source timeline has focus at startup. Click it to select it again. Text fields and dialogs keep their own keys.

| Key (timeline selected) | Action |
| --- | --- |
| Space or K | Play or pause. Play is forward at the normal rate |
| J | Play in reverse. Press again to cycle 1x, 2x, 4x, and 8x |
| L | Play forward. Press again to cycle 1x, 2x, 4x, and 8x |
| Left / Right (tap) | Step one media frame back or forward |
| Left / Right (hold) | Play in reverse or forward at 0.5x until release |
| Shift + Left / Right | Seek 5 seconds |
| Home / End | Go to the start or end of the active timeline |
| M | Add a marker at the playhead. Type optional text, pick an optional color, press Enter |
| I, then O | Select a range in either direction |
| Enter | Add the selected clip to Moments |
| Escape | Clear a pending In or a selection |
| I, then M | Open the marker editor for that range |
| + / - | Zoom the timeline |

Frame steps use nearby video packet timestamps from local ffprobe, including variable frame rate media. The first step in an uncached area waits for a background scan. A scan reads past the window in decode order, so reordered B-frames are complete, and a media file replaced at the same path is scanned again. If timestamps are unavailable, steps use the decoder's nominal frame rate, or 30 fps when unknown. The API reports this fallback in `transport.frame_step_timing`. Reverse playback runs on the editor clock and moves the picture with exact seeks, because the native player does not decode backward.

| Key (anywhere) | Action |
| --- | --- |
| Escape | Close a dialog or clear a focused search |
| Cmd/Ctrl + F | Search chat and transcript |
| Cmd/Ctrl + O | Import or analyze a source |
| Cmd/Ctrl + S | Save a project |

## Edit a Moment

Double-click a clip in **Moments**, or select **Open**. The clip editor starts at sequence time zero. Use **Source** or **Esc** to return to the VOD. **Open** keeps the current VOD position. A double-click first seeks to the clip start. Returning to Source keeps that position. **Resume** reopens an edited sequence. **Preview** in Moments always plays the original range.

![Native clip editor with a synthetic test pattern and demo waveform](assets/clip-editor.png)

1. Click a segment, then scrub the ruler. Press **S** to split. Split at both ends of an unwanted part, then select it.
2. Press **Delete** to leave a gap. **Shift+Delete** closes the gap on that track only. Drag a segment to move it or use **Earlier** and **Later** to exchange neighbors.
3. Select **T1**, **T2**, or **T3**. **Append** adds a source clip to the end of that track. **At playhead** places it at the current sequence time. Segments on the same track cannot overlap. Each segment keeps its video and audio together. The highest active track supplies the picture. All active tracks contribute sound.
4. Use **Inspector** to set track volume, segment volume, zoom, **Center X**, and **Center Y**. For a fade, zoom, or pan, set a starting value and click **+ Keyframe**. Move the playhead within the segment and adjust the slider. Each adjustment creates or updates a key at that time. Use **<** and **>** to visit keys. **Reset** removes all keys for that control.
5. Use the timeline keys above. **Space/K** toggles playback. **J/L** shuttles up to 8x. Reverse playback is silent. Tap an arrow to step one frame, hold to play at half speed, or use **Shift+Left/Right** to jump 5 seconds. Use **Cmd/Ctrl+Z** to undo and **Cmd/Ctrl+Shift+Z** to redo while the clip is open.
6. **Save project** stores all sequences and original source ranges. Closing the editor clears its undo history. The recording and transcript times stay unchanged.

In the editor, **M** bookmarks the original VOD time of the visible picture. **I**, **O**, then **Enter** saves a new Moment with the selected tracks, cuts and keyframes. Use **I**, then **M** to name a range before saving it. **Resume** opens the saved edit. Its source range spans the earliest and latest source times used in the selection. **Esc** clears In/Out first, then returns to the VOD. **Cmd/Ctrl+F** returns to source search. **Cmd/Ctrl+O** returns to source import.

The editor uses three linked audio/video tracks from the same VOD. Zoom ranges from 1x to 4x. Track and segment volumes range from 0% to 100% and multiply together. Preview uses independent native decoders. Slow media seeks can delay a cut or the start of a layer.

### Frame and export a clip

Click **Source ratio** in the program monitor to switch to **Shorts 9:16**. Click again to restore the source ratio. The setting applies to the whole sequence. The preview fills the frame and crops the excess. Each segment has its own framing. **Center X** moves the crop from left to right and **Center Y** moves it from top to bottom. At 50% the crop is centered. An axis only moves when the picture extends beyond that edge. Add keys on either axis to follow a subject.

Click **Export MP4** and enter a new local file path. Keep the app open until the job finishes. Export renders the full sequence with cuts, black gaps, the top picture, mixed audio and keyframes. To export a range, save it as a Moment and open it first. Output uses H.264 at 30 fps and AAC audio. Video keeps the source display ratio with square pixels. Shorts use 1080 x 1920. Captions are selectable MP4 text. The player controls their appearance. Preview fonts and styles do not export. Some platforms hide text tracks. Export requires local video, ffprobe and FFmpeg with libx264. Existing files are never replaced. Export uses batches of up to 24 video inputs. For dense cuts, the exporter mixes the audio in separate passes and samples the picture at each output frame.

Scripts can use the editor's `apply` action with `{"op":"set_vertical","vertical":true}` and use `center_x` or `center_y` with `set_value` and `set_key` (0 to 1). Send `{"command":"export_timeline","path":"/path/clip.mp4"}` with the editor open. Include `expected_version` from the editor status to reject a changed clip. Use the returned job ID with status or `cancel_job`.

### Subtitle a clip

![Subtitle editor with Comic gold on a synthetic test video](assets/subtitle-editor.png)

1. Open **Subtitles**, choose the dialogue track and select **Generate from transcript**. Commas and periods start a new line after the word. The editor removes these marks by default. Set **Commas & periods** to **Keep** before generation to show them. You can also adjust the pause and word limits or choose **One word**.
2. Use **Zoom to words** beside the CC lane to see words near the playhead. Click a word to split before it. Drag a teal divider to move words between two neighboring subtitles. Click the divider to merge them. Each change takes one Undo. Words with overlapping times stay together when you drag a divider.
3. Click the text in the right inspector to correct it. Press Enter or click away to apply, Shift+Enter for a line break, or Esc to cancel. The buttons under the text split after a word. **S** splits at the word nearest the playhead.
4. Drag an amber block to move the whole subtitle. Drag an edge to trim it. Use **+ Add** in a gap or **Delete** to remove a selected subtitle.
5. Open **Preset** to choose **Comic gold**, **Blue pop** or a saved style. Open **Font** to choose a bundled or installed font family. Type in either menu to filter the list. Use the arrow keys and Enter or click a result.
6. Adjust the size, uppercase, fill, outlines, shadow and bottom margin. Click a color swatch to enter a hex color. The style applies to the whole clip.
7. Click **Save preset**, enter a unique name and select **Save preset**. The preset is available in all projects on this computer. Projects keep the style and font name. If the font is missing, the preview uses IBM Plex Sans.

The preview and saved project include subtitles. The CC lane keeps its own timing when you rearrange video. Shortening the sequence trims or removes subtitles past the new end. Undo restores them. Generate after the main cuts. Regenerating replaces manual text and timing edits after confirmation. It keeps the style. Saving an In/Out range as a Moment copies its subtitles.

## Scripting and headless mode

The API is off by default. The top bar enables it for this session. Settings can enable it for future launches. CLI activation prints one JSON discovery record containing the URL, port, and process token to stdout. Logs go to stderr.

```sh
cargo run -p cliptit-studio -- --headless --scripting-api
```

Use the returned URL and token:

```sh
curl -H "Authorization: Bearer $CLIPTIT_TOKEN" "$CLIPTIT_URL/commands"
curl -H "Authorization: Bearer $CLIPTIT_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"command":"seek","position_ms":340200}' "$CLIPTIT_URL/command"
```

`GET /status` is cheap to poll. `GET /state` includes the full project. Commands cover project IO, import jobs, cancellation, seek/play/rate, zoom, search, selection, markers, and settings. The listener uses `127.0.0.1`, a random port by default, a 256-bit process token, strict Host validation, and no browser origins or CORS.

For a server build without Rune or the window stack:

```sh
cargo build -p cliptit-studio --no-default-features
./target/debug/cliptit-studio --headless --scripting-api
```

The core tracks unsaved work and refuses to replace it without an explicit policy. The window asks first. Scripts pass `"discard_unsaved": true` to replace unsaved work on purpose. Both modes keep crash recovery snapshots. [Project safety and recovery](docs/recovery.md).

For one batch command, use `--command '<JSON>'`. Add `--wait` for a `start_job` command. Add `--save PATH` to keep its project results before the process exits. The save runs only after the command and job succeed; a failed job leaves the destination untouched. With `--save`, stdout is one JSON record with `result` and `saved_project`. Use `--settings PATH` for an isolated settings file. [Full API contract](docs/api.md).

```sh
./target/debug/cliptit-studio --project source.cliptit.json \
  --command '{"command":"start_job","request":{"operation":"waveform","bucket_ms":100}}' \
  --wait --save analyzed.cliptit.json
```

## Prepare a stream from one link

Open **Import source**, keep **Prepare stream** selected, paste a YouTube or Twitch VOD link, and press **Prepare**. One preparation produces playable media, replay chat, a waveform, a word-timed transcript, YAMNet class bands, and the chat activity and unique-author graphs. The same workflow is API command `prepare_source` and, headless:

```sh
cliptit-studio --command '{"command":"prepare_source","url":"https://www.twitch.tv/videos/ID"}' --wait --save stream.cliptit.json
```

The preflight checks dependencies and models before any download or decoding. When something is missing, the preparation stops with status `needs_setup` and lists each dependency group and model download with its size and license. Nothing installs or downloads until you agree in the dialog, or pass `install_dependencies` and `allow_model_download` to `retry_preparation`. That consent covers only the model downloads the last setup list named; `preparations[].approved_downloads` records them. A different `asr_model` withdraws earlier download consent. `retry_preparation` with `asr_model` and `plan_only: true` checks setup for the new model and stops with its list, and the dialog does this when you pick another model. Use `allow_partial` to run only the stages that are ready.

Consent to replace the open project (`discard_unsaved`) is bound to the project as it is when you start or retry the preparation. If the source is replaced (even by a reload of the same project), the preparation becomes `stale`. If you edit the project or start another job before the new media replaces it, the preparation fails with that reason and does not replace anything; retry asks again.

Each stage runs as an ordinary cancellable job. Stage status, job progress, partial failures, and a result summary appear in the dialog and in `get_status` under `preparations`. `cancel_preparation` stops the workflow and its jobs. `retry_preparation` reruns only unfinished stages on the exact source and generation the media stage made; it refuses after the source changes. Preparations live only in the process that started them (the app or an API server). A batch `--command` cannot retry one; run `prepare_source` again with the same link instead. Completed results for the same link, media file, clock, model files, and options are reused, so a retry does not download the VOD again or repeat full-length inference. A chat download with a message limit is never reused as complete chat.

Transcription uses the native GGUF helper. The preparation and plain transcription or audio-class jobs select a validated local model: the saved choice, or the best model found under the model roots. Roots are `<app data>/models`, `CLIPTIT_MODEL_DIRS`, folders added with `add_model_root`, the HEX model folder, the pinned Hugging Face cache repositories, and the TF Hub cache. Discovery uses fixed depth and entry limits and reads GGUF metadata (`general.architecture`, `stt.variant`) or the YAMNet SavedModel layout. A Parakeet request never runs Cohere weights. `list_models` and `select_model` show and change the choice. Consented downloads use pinned HTTPS sources, staging files, size and SHA-256 checks for GGUF files, and a free-space check.

## Media adapters

Use a Python environment for only the adapters you need:

```sh
python3.12 -m venv .venv
.venv/bin/python -m pip install -e './helpers[downloads,yamnet]'
export CLIPTIT_PYTHON="$PWD/.venv/bin/python"
cargo run -p cliptit-studio -- --doctor
```

`--doctor`, the Settings **Check local setup** button, and API command `check_setup` inspect the same selected helper environment. They report missing tools and packages without loading or downloading models. [Complete setup, pinned downloads, and checksum checks](docs/setup.md).

The setup dialog also installs dependency groups on request. It can create and remember a managed Python 3.12 environment, install download or optional ML packages, and use an installed package manager for missing system tools.

VOD acquisition uses yt-dlp. YouTube replay chat uses the yt-dlp `live_chat` downloader. Twitch replay chat uses chat-downloader with the query hash that yt-dlp maintains. The adapter prefers H.264/AAC MP4 and makes a compatible proxy when needed. Original fallback media stays beside its proxy. Media downloads use durable application storage. Run VOD import first, then import chat and other analysis for the active source.

Waveform generation streams audio and writes min/max/RMS peaks with multiple resolutions. YAMNet runs locally through the optional TensorFlow adapter. Classification requires its packages and an explicit model-download action or a local SavedModel.

Native transcription runs `cliptit-asr` with a local GGUF file. It supports Parakeet, Cohere Transcribe 2, and Transcribe 2 Nano through HEX's pinned transcribe.cpp runtime. Select the model family and enter its GGUF path in the Transcribe dialog. Word times come from the model. The adapter preserves overlapping and zero-width words, clamps padding at chunk boundaries, and fails on incomplete or untimed speech output. Model download consent is off by default in each inference action; enable it explicitly to let a Python adapter fetch missing weights.

The optional Python adapters also support NeMo Parakeet and the current Transformers Cohere models. They require separate extras and large local model dependencies. [Helper setup](docs/helpers.md), [native ASR and model references](docs/native-asr.md).

Environment overrides: `CLIPTIT_PYTHON`, `CLIPTIT_HELPER`, `CLIPTIT_ASR`, `CLIPTIT_JOB_DIR`, and `CLIPTIT_MODEL_DIRS`. These select installed programs, durable job storage, and extra model folders. No commands execute through a shell.

## Check

Pull requests run standard Linux headless and native macOS checks, each with
a 15-minute limit. They test Rust, offline provider fixtures, real local media
helpers, and the HTTP workflow. Native builds and playback are also tested
locally. CI uses the pinned Rust toolchain and Cargo lockfile. It does not
download model weights or contact video providers.

```sh
cargo fmt --all --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
python3 -m unittest discover -s helpers -p 'test_*.py'
python3 scripts/smoke_api.py
```

The smoke script needs freshly built binaries and FFmpeg/ffprobe. It exercises the real headless HTTP server and real media jobs. Native UI checks use Rune's own renderer:

```sh
./target/debug/cliptit-studio --demo --snap artifacts/workspace.png
./target/debug/cliptit-studio --demo --tree
```

Tests cover timing, source offsets and gaps, project rollback, word seeking, analytics, cancellation including descendants, API security/lifecycle, and native UI input. Model unit tests use a controlled backend. Separate local integration runs used real Parakeet/Cohere/YAMNet weights on generated English speech. These checks do not establish recognition accuracy on VTuber recordings. Live YouTube/Twitch acquisition still needs verification.

## Design and next steps

[Product definitions](docs/product.md), [architecture](docs/architecture.md), [upstream research](docs/research.md), and [visual design](docs/ui-design.md) describe the contracts and decisions.

[Validation results](docs/validation.md) record the checks, review corrections, and remaining test limits. [Timeline measurements](docs/performance.md) cover a synthetic four-hour source.

Diarization, resumable model jobs, bundled model provisioning, and signed cross-platform packages are later work. Project storage is versioned JSON; large imported artifacts are limited to 256 MiB.

The native UI was built and checked on Apple silicon. Other platform runtimes need their own validation. See [third-party notices](THIRD_PARTY_NOTICES.md) before distributing the application or model weights.

ELI5 TL;DR: The app puts the video, spoken words, chat, and sound on one clock. Click an item to jump to that moment. Scripts can use the same controls, and local models need their packages and weights first.
