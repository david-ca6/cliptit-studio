# Research status

This is an upstream research snapshot. Its proposals describe options considered during development. Use README.md, docs/api.md, and docs/native-asr.md for the implemented contracts and current verification limits.

# CliptIt Studio Technical Research and Architecture Review

Date: 2026-12-10
Workspace: `/Users/dca/.t3/projects/cliptit-studio`
Scope: Research and architecture review only (no application source edits).

## 1. Executive Summary

CliptIt Studio can be built as a single native Rust workspace combining:

1. **Rune (`anomalyco/rune`)** for the native GPU-rendered NLE UI. Current Rune `dev` already includes far more NLE infrastructure than a greenfield GUI toolkit: `rune-headless::dock::DockLayout`, `rune-kit-core` (`studio` feature) with `Timeline` (frame-accurate virtualized clip/track/ruler/snap/ripple editor), `MediaViewer`, `LineChart`/`BarChart`, `ZoomPan`, and `rune-media` with `Player` (zero-copy macOS AVFoundation/IOSurface, Windows Media Foundation/D3D12, Linux GStreamer via `dlopen`), `Thumbnails`/`ThumbnailStripPool`, `ShuttleTransport`, and `WaveformMipmap`/`WaveformBuilder`.
2. **HEX-inspired local ASR (`anomalyco/hex` + `anomalyco/transcribe.cpp`)** for on-device GGUF speech recognition on Metal, Vulkan, CUDA, and CPU without Python or cloud services. Both **NVIDIA Parakeet TDT 0.6B v2/v3** and **Cohere Transcribe 2.0 / 2.0 Nano** already have pinned Q8_0 GGUF artifacts and native word-level timestamp support wired in `anomalyco/transcribe.cpp` (`0.6.0`, branch `hex/0.6.0-cohere-v2`).
3. **A streaming single-pass multi-hour media analysis pipeline** that decodes 16 kHz mono PCM once (via `symphonia` + `opuscule`, or `ffmpeg` sidecar for exotic VOD containers) and fans out bounded chunks into:
   - `WaveformMipmap` (peak/RMS pyramid),
   - **YAMNet** (pure-Rust 16 kHz log-mel STFT frontend + MobileNetV1 ONNX backbone via `tract-onnx` or `ort`) for per-hop semantic audio coloring,
   - **Silero VAD v6.2** (GGUF via `transcribe-cpp`) for silence skipping and anti-hallucination gating,
   - **ASR chunking** (quiet-cut <= 30 s or <= 35 s windows) with an exact cumulative 16 kHz sample offset counter so 4-12 hour VODs maintain zero timestamp drift and flat RAM usage.
4. **A shared scriptable command core** consumed identically by the Rune UI, `--headless` CLI/daemon mode, `--scripting-api` stdout schema discovery, and an **opt-in loopback HTTP API** (`127.0.0.1:0` with ephemeral bearer token, Host-header pinning, zero CORS, and no unintended persistence).

Key objections and gaps surfaced during inspection:

- **Rune pin divergence vs HEX:** HEX pins an older Rune commit (`ba590863`) with 9 `[patch.crates-io]` entries including four `accesskit_*` crates. Current Rune `dev` (`6aa5403a`) renamed AccessKit adapters into internal path crates (`rune-accesskit-*`) and only patches 5 crates (`winit`, `sctk-adwaita`, `parley_engine`, `wgpu-hal`, `naga`). Copying HEX's patch table verbatim will fail Cargo resolution.
- **HEX `Pieces` does not track cumulative sample offsets for timed multi-hour files:** HEX's `file_transcript.rs` calls `transcribe(..., TimestampLevel::None)` and `Pieces` only tracks approximate source frame position (`position_ms`) for progress UI. CliptIt Studio must maintain an exact emitted 16 kHz sample cursor per piece to anchor word timestamps across multi-hour VODs.
- **Rune `Timeline` does not paint per-bin colored waveforms or engagement curves inside clip lanes:** `rune-kit-core::timeline::paint` renders solid tinted clip rectangles (`ClipTone` / `Option<Color>`). YAMNet-colored waveforms and chat/audio engagement graphs must be rendered in dedicated synchronized `LiveShape` canvas lanes sharing `TimelineViewport` math (`frame_to_x`, `visible_frame_range`, `zoom_around_x`).
- **YouTube/Twitch VOD and chat acquisition is inherently fragile:** Official APIs do not provide VOD chat replay dumps or raw video downloads. Relying on user-installed or managed external tools (`yt-dlp`, `ffmpeg`, `TwitchDownloaderCLI` or `chat_downloader`) behind a clean Rust adapter trait is far safer and easier to update than hardcoding InnerTube/Twitch GQL scrapers in Rust.
- **FFmpeg licensing boundary:** Never statically link GPL-enabled FFmpeg into an MIT/Apache desktop binary. Use pure-Rust `symphonia` + `opuscule` (MPL-2.0) and Rune's native OS media players (`AVFoundation` / `Media Foundation` / `GStreamer dlopen`) for playback and audio decode, invoking system `ffmpeg` only as an external CLI subprocess when remuxing, exporting clips, or handling unsupported codecs.

---

## 2. Exact Pinned Reference SHAs and Source Links

All repository commits and artifact revisions below were verified directly against `/tmp/cliptit-rune-reference`, `/tmp/cliptit-hex-reference`, and upstream Hugging Face / GitHub sources on 2026-12-10.

### 2.1 Core Reference Repositories

| Component | Repository URL | Exact Pinned SHA / Version | Notes |
| --- | --- | --- | --- |
| Rune (current `dev`) | `https://github.com/anomalyco/rune` | `6aa5403addb5a41bc521a2ec8248a07d9ca768ec` | Cloned at `/tmp/cliptit-rune-reference`; edition 2024; `rust-toolchain.toml` pins `1.99.1`; requires 5 `[patch.crates-io]` entries. |
| HEX (current `dev`) | `https://github.com/anomalyco/hex` | `68f866e9c77bfd86b2b4b6d32f6a9fc207768a78` | Cloned at `/tmp/cliptit-hex-reference`; version `3.7.0`; edition 2024. |
| Rune (as pinned by HEX) | `https://github.com/anomalyco/rune` | `ba5908636fc9d4dae6a3fd40ba67d495bb36c260` | Referenced in HEX `Cargo.toml`; older than current Rune `dev` (still uses 9 patches including `accesskit_*`). Do not copy this older pin for a new project. |
| `transcribe.cpp` (HEX fork) | `https://github.com/anomalyco/transcribe.cpp` | `48a100638f108a5c65ebce08658fb05a08cdf000` | `transcribe-cpp = "=0.6.0"`, branch `hex/0.6.0-cohere-v2`; includes Cohere v2, Metal residency heartbeat, Vulkan shader subset, Parakeet vocab bias, Fluid Speech Pro pre-block. |
| `transcribe-rs` (optional ref) | `https://github.com/cjpais/transcribe-rs` | `e37c66b6df43af51fde8dec34f98a07aaf09564c` | Optional ONNX benchmark dependency in HEX (`feature = "onnx-benchmark"`). |

### 2.2 Pinned On-Device ASR and VAD Model Artifacts (from HEX `src/transcription/artifacts.rs` and `THIRD_PARTY_NOTICES.md`)

| Model | Upstream Model Card | Pinned GGUF Repo and Commit SHA | Artifact File, Size, and SHA-256 |
| --- | --- | --- | --- |
| Parakeet TDT 0.6B v2 | `https://huggingface.co/nvidia/parakeet-tdt-0.6b-v2` | `https://huggingface.co/handy-computer/parakeet-tdt-0.6b-v2-gguf/tree/07cee0616125a08ef619729bb47f40ef747e4bc4` | `parakeet-tdt-0.6b-v2-Q8_0.gguf`, 729,574,912 B, SHA-256 `f0d0e99cebb6d3b83f1f7069b82b5d3c2e39a54545b0da039cb4bafd9c4e5caa` |
| Parakeet TDT 0.6B v3 | `https://huggingface.co/nvidia/parakeet-tdt-0.6b-v3` | `https://huggingface.co/handy-computer/parakeet-tdt-0.6b-v3-gguf/tree/85ac09ea12fc4b1112fa76810059364bc6adc9de` | `parakeet-tdt-0.6b-v3-Q8_0.gguf`, 739,508,576 B, SHA-256 `5859f77944efcd8eafa23a6350731960b2b55b2203df51f319665c807d802cc7` |
| Parakeet Unified English 0.6B | `https://huggingface.co/nvidia/parakeet-unified-en-0.6b` | `https://huggingface.co/handy-computer/parakeet-unified-en-0.6b-gguf/tree/7e948f21b7bdbac698d3318db9d350f1096f3b6c` | `parakeet-unified-en-0.6b-Q8_0.gguf`, 731,357,568 B, SHA-256 `4b50b6dd862bf6e346929aaf4f5eaacec003bfa3f56462d6c874b41ef2f38795` |
| Cohere Transcribe 2.0 (2.15B) | `https://huggingface.co/CohereLabs/cohere-transcribe-2.0` | `https://huggingface.co/handy-computer/cohere-transcribe-2.0-gguf/tree/c5ee570b152bafdede71a08da15a10526d889209` | `cohere-transcribe-2.0-Q8_0.gguf`, 2,352,361,856 B, SHA-256 `5541edf296d1c2eac72aa299d653ad750dc1161c8986e1a3df560c3f1507d9ca` |
| Cohere Transcribe 2.0 Nano (0.45B) | `https://huggingface.co/CohereLabs/cohere-transcribe-2.0-nano` | `https://huggingface.co/handy-computer/cohere-transcribe-2.0-nano-gguf/tree/e964315c3683c5c767418452ccce0819f455ac11` | `cohere-transcribe-2.0-nano-Q8_0.gguf`, 527,797,280 B, SHA-256 `2afb16bce03e75f2c25aefc3dbc0eaba8734a98a6ddb3bba50147d6b6fcbcd89` |
| Silero VAD v6.2 | `https://github.com/snakers4/silero-vad` | `https://huggingface.co/handy-computer/silero-vad-v6.2-gguf/tree/a9b2d61c20ae4ddf3644edb34969e8185a485448` | `silero-vad-v6.2-F32.gguf` |

### 2.3 Additional External References

- YAMNet official source (Google Research AudioSet): `https://github.com/tensorflow/models/tree/master/research/audioset/yamnet`
- `yt-dlp`: `https://github.com/yt-dlp/yt-dlp`
- `TwitchDownloader` (`TwitchDownloaderCLI`): `https://github.com/lay295/TwitchDownloader`
- `chat-downloader`: `https://github.com/xenova/chat-downloader`
- `tract` (`tract-onnx`): `https://github.com/sonos/tract`
- `ort` (ONNX Runtime Rust bindings): `https://github.com/pykeio/ort`

### 2.4 Local Host Toolchain Verified

- OS: macOS 26.6 (`arm64`, Apple Silicon)
- Rust: `rustc 1.100.1`, `cargo 1.100.1`
- Media/CLI tools on `PATH`: `ffmpeg 9.0.1`, `yt-dlp 2026.07.04`, `chat_downloader` present; `TwitchDownloaderCLI` not installed locally.

---

## 3. Inspection of Rune and HEX

### 3.1 Rune (`6aa5403addb5a41bc521a2ec8248a07d9ca768ec`)

Rune is a pre-release native GPU-rendered Rust UI framework (MIT, edition 2024). Key findings from `Cargo.toml`, `ARCHITECTURE.md`, `crates/rune/README.md`, `crates/rune-kit-core`, `crates/rune-headless`, and `crates/rune-media`:

- **Mandatory Workspace `[patch.crates-io]` Block:** Cargo does not inherit `[patch.crates-io]` from git dependencies. Every workspace depending on Rune `6aa5403a` must declare the exact same git URL and rev for Rune and its 5 patched crates:
  - `winit`, `sctk-adwaita`, `parley_engine`, `wgpu-hal`, `naga`.
  - AccessKit adapters (`rune-accesskit-*`) and `tiny-skia-path` are internal path crates inside Rune and must NOT be listed in `[patch.crates-io]`.
- **Single-Thread Frame Model + Background Workers:** View builds, Taffy 0.15 layout, animation sampling, and 128-byte uber-quad instance emission run on the UI thread. Blocking work uses `rune::task::spawn`, `rune::task::serve`, and `rune::Latest<T>` (ideal for live transcript search without blocking frames), waking the UI via `Waker`. High-frequency scrubbing/playhead/zoom updates use `Live<T>` / `LiveShape` + `Tx::live_only()` with zero view commits per frame.
- **Built-in NLE / Studio Primitives:**
  - `crates/rune-headless/src/dock.rs`: Binary split-tree `DockLayout` with split/move/swap/maximize/restore, drop-zone hit testing, and optional `serde` layout persistence.
  - `crates/rune-headless/src/split_drag.rs` and `zoom_pan.rs`: Resizable split panes and zoom/pan math.
  - `crates/rune-kit-core/src/timeline/` (enabled via `rune-kit` or `rune-kit-core` `studio` feature): Virtualized frame-accurate `Timeline` + `TimelineState` with `LiveShape` ruler/lanes/overlay, integer `Frame` coordinates (`i64`), cursor-anchored zoom (`zoom_around_x`), zoom-invariant snap (`~10 px`), markers, and atomic `Begin -> Preview -> Commit | Reject` move/trim/ripple transactions.
  - `crates/rune-kit-core/src/media_viewer/`: Zoomable media viewport with annotations and state machine.
  - `crates/rune-kit-core/src/chart/`: `LineChart` and `BarChart` with hover bands and theme tokens (usable for summary charts, though multi-hour synchronized zoomable engagement graphs are better served by a dedicated `LiveShape` lane sharing `TimelineViewport`).
  - `crates/rune-media`:
    - `Player`: macOS AVFoundation (`IOSurface` zero-copy `CVMetalTextureCache`), Windows Media Foundation + WASAPI, Linux GStreamer 1.0 via runtime `dlopen` (no `-dev` headers needed at build time).
    - `WaveformMipmap` / `WaveformBuilder` / `WaveformJob`: Off-UI-thread streaming peak (`min`/`max`) and `rms` mipmap pyramid (`DEFAULT_BASE_SAMPLES_PER_BIN = 256`, `DEFAULT_MAX_LEVELS = 16`, explicitly sized to cover >20 hours of 48 kHz audio), with `Waker` progress and cancellation.
    - `Thumbnails` / `ThumbnailStripPool`: GOP-batched filmstrip decoding and cache budget.
    - `ShuttleTransport` / `MultiTrackMixer` / `FrameClock` (`RationalTime`, `FrameRate`).
- **Large Virtualized Lists:** `El::virtual_rows` mounts only visible rows plus overscan and skips view rebuilds during pure scroll, making multi-hour transcripts (20,000-100,000+ words / thousands of cue rows) fast to scroll and search.
- **Headless UI Testing vs App `--headless` Mode:** Rune's built-in `tooling` module (always on in debug, opt-in via `features = ["tooling"]` in release) handles `--snap`, `--tree`, `--script`, `--trace`, `--strip`, `--video`, `--list-scenes`. CliptIt Studio's own `--headless` and `--scripting-api` flags should be parsed in `main` BEFORE invoking `rune::App::run`, keeping Rune's visual snapshot harness cleanly usable for automated GUI regression tests (e.g., via a `--rune-tooling` passthrough or subcommand, just as HEX uses `hex app -- --snap ...`).

### 3.2 HEX (`68f866e9c77bfd86b2b4b6d32f6a9fc207768a78`)

HEX is a local voice dictation and meeting transcription app built with Rust + Rune + `transcribe.cpp` (MIT). Key reusable patterns and concrete caveats found in source:

- **Single Unified Native Inference Engine (`transcribe-cpp`):** HEX links `anomalyco/transcribe.cpp` (`0.6.0`, `48a10063`) across macOS (Metal), Linux (Vulkan/CPU), and Windows (Vulkan on x64, CPU on ARM64). It avoids bundling Python or PyTorch and shares one GGUF model loader for Parakeet, Cohere v2, Whisper, Qwen3-ASR, Nemotron, Granite, and Silero VAD.
- **Session Rotation Prevents Memory High-Water Pinning (`src/transcription/gguf_session.rs`):** `OfflineGgufSession::run_as` intentionally drops the `transcribe_cpp::Session` after every chunk run and creates a fresh session, so per-run scheduler scratch buffers never accumulate across long recordings.
- **Strict Native Timestamps Contract (`src/transcription/transcript.rs`, `src/local_api/timestamps.rs`):**
  - `TimestampLevel` (`None`, `Segment`, `Word`) enforces that timings are **always native** from the model's `capabilities.max_timestamp_kind`. Nothing estimates word times from text length or chunk boundaries.
  - Padding added before inference (minimum duration or trailing silence) can cause end timestamps to overshoot real audio length; HEX clamps `[start_ms, end_ms]` to `[0, duration_ms]` with `end_ms >= start_ms`.
- **Quiet-Point Chunking (`gguf_session.rs::quiet_cut`, `chunk_ranges`):** Cuts long clips at the midpoint of the quietest 100 ms span inside the last 5 seconds of each window (adapted from Cohere's reference processor), reducing mid-word cuts and sentence-boundary artifacts.
- **Model-Specific Chunk Caps (`models.rs::max_audio_chunk_samples`):**
  - `cohere_asr` / `cohere_v2`: capped at **35,000 ms** (35 s = 560,000 samples at 16 kHz), because Cohere's encoder capacity exceeds its recommended transcription window and looping can occur on trailing silence (HEX also salvages `OutputRepetition` and `OutputTruncated` partial outputs).
  - `whisper`: capped at **30,000 ms** (30 s), with Silero VAD edge trimming to prevent hallucinations on silence.
  - `parakeet`: uses the GGUF file's `capabilities.max_audio_ms` (0 means unbounded by model header, though practical chunking is still needed for bounded RAM and progress reporting on multi-hour VODs).
- **Audio Decode Pipeline (`src/transcription/pieces.rs`):** Uses `hound` for WAV and `symphonia` (`0.5.5`, MPL-2.0) + `opuscule` (`0.2.2`, MPL-2.0) for MP4/M4A/MOV/MKV/WebM/Ogg/Opus/MP3/AAC/FLAC/CAF/AIFF, streaming through `rubato` (`StreamingResampler`) to 16 kHz mono `f32` in <= 30 s pieces.
- **Gap in HEX's File Pipeline for CliptIt Studio:** HEX's `file_transcript.rs` runs `Pieces` with `TimestampLevel::None` and joins plain text; `Pieces` does not return the exact cumulative 16 kHz sample offset of each emitted piece. CliptIt Studio must extend the piece iterator to emit `(start_sample_16k: u64, samples: Vec<f32>)`.
- **Local Loopback API Security Pattern (`src/local_api.rs`, `discovery.rs`, `http.rs`):**
  - Binds strictly to `127.0.0.1:0` (OS-assigned ephemeral port).
  - Generates a cryptographic ephemeral bearer token via `getrandom`, checked with `constant_time_eq`.
  - Validates the HTTP `Host` header against loopback origins (`127.0.0.1`, `localhost`) before checking auth (mitigates DNS rebinding).
  - Emits **no CORS headers** and sets `Cache-Control: no-store`, `X-Content-Type-Options: nosniff`.
  - Enforces strict header/body byte caps and read deadlines (`MAX_HEADER_BYTES`, `HEADER_DEADLINE`, bounded body reads).
  - Supports an `--embedded` mode that writes a single JSON `ready` line `{ type, url, token, apiVersion, pid }` to stdout with no discovery file on disk and ties process lifetime to stdin EOF.

---

## 4. Official ASR Model Timing Guarantees: Parakeet vs Cohere Transcribe 2 + Nano

### 4.1 Model Comparison Matrix

| Model | Params / Q8_0 GGUF Size | Languages & Auto-Detect | Native Timestamp Granularity | Single-Pass Window / Recommended Chunk | Measured Speed (HEX / `transcribe.cpp`) | Accuracy (LibriSpeech test-clean Q8_0) | Upstream License |
| --- | --- | --- | --- | --- | --- | --- | --- |
| **NVIDIA Parakeet TDT 0.6B v2** | 0.6B / 729.6 MB | English only (`en`) | **Native word + segment** (TDT predicts token + duration directly) | Official NeMo: up to 24 min (full attn) / 3 hr (local attn); practical chunking: 30-120 s for streaming RAM/progress | ~55x RT | 1.69% WER | **CC BY 4.0** |
| **NVIDIA Parakeet TDT 0.6B v3** | 0.6B / 739.5 MB | 25 European languages; built-in auto-detect (no language hint) | **Native word + segment** (TDT token+duration head) | Same as v2 (24 min full / 3 hr local in NeMo; 30-120 s chunks in `transcribe.cpp`) | ~33x RT | 1.94% WER (4.88% FLEURS en) | **CC BY 4.0** |
| **NVIDIA Parakeet Unified English 0.6B** | 0.6B / 731.4 MB | English only (`en`) | **Native word + segment offline**; segment-level in buffered streaming mode | Offline: unbounded header (`max_audio_ms == 0`); Streaming: buffered 5.6 s left / 1.04 s chunk / 1.04 s right | ~163x RT | 1.60% WER (4.01% FLEURS en) | **NVIDIA Open Model License** |
| **Cohere Transcribe 2.0** | 2.15B / 2.35 GB | 14 languages (ar, zh, nl, en, fr, de, el, it, ja, ko, pl, pt, es, vi); built-in auto-detect | **Native word + segment** (dedicated encoder timestamp heads, ~10 ms resolution; also supports forced alignment in Transformers) | Reference processor chunks at **<= 35 s** (hard-capped at 35,000 ms in HEX) | ~93x RT (M5 Ultra Metal), ~9.4x RT (Ryzen 7 PRO 4750U Vulkan) | 1.37% WER (4.31% FLEURS 14-lang mean; 3.27% en) | **Apache 2.0** |
| **Cohere Transcribe 2.0 Nano** | 0.45B / 527.8 MB | Same 14 languages; built-in auto-detect | **Native word + segment** (same `cohere_v2` encoder timestamp head architecture) | Reference processor chunks at **<= 35 s** (hard-capped at 35,000 ms in HEX) | ~110x RT (M5 Ultra Metal), ~31.3x RT (Ryzen 7 PRO 4750U Vulkan) | 1.59% WER (5.67% FLEURS 14-lang mean; 4.05% en) | **Apache 2.0** |

### 4.2 Detailed Timestamp Guarantees and Failure Modes

1. **Parakeet TDT 0.6B v2 and v3:**
   - **Mechanism:** Token-and-Duration Transducer (TDT) natively outputs both subword token IDs and discrete frame durations during greedy/beam decoding. Word timestamps aggregate constituent subword spans directly on the FastConformer subsampled frame grid (80 ms encoder frame stride on 10 ms mel frames with 8x subsampling).
   - **Guarantee:** True model-native word and segment timestamps with zero separate forced-alignment pass, deterministic monotonic ordering, and low drift inside a chunk.
   - **Caveats:** Subword-to-word timing quantization is bound to the FastConformer frame step (~80 ms); punctuation and leading whitespace merge onto adjacent words.
2. **Parakeet Unified English 0.6B:**
   - **Mechanism:** Unified offline/streaming FastConformer transducer.
   - **Guarantee:** Offline runs emit native word/segment timestamps. Requires 400 ms trailing silence padding (`UNIFIED_ENGLISH_TRAILING_SILENCE_SAMPLES = 6400` in HEX) so final words and closing punctuation emit reliably; timestamps must then be clamped to true audio duration.
   - **Caveat:** HEX notes (`gguf_session.rs:406-416`) that buffered streaming Parakeet models exhibit first-word timestamp lag relative to audio onset; for VOD/NLE editing, always use **offline chunked decoding**, never live buffered streaming mode.
   - **License caveat:** Governed by the **NVIDIA Open Model License**, not CC-BY-4.0 or Apache-2.0. Prefer Parakeet TDT v3 (CC-BY-4.0) or Cohere Transcribe 2.0 Nano (Apache-2.0) as the default downloadable model if permissive-only defaults are desired.
3. **Cohere Transcribe 2.0 and 2.0 Nano (`cohere_v2`):**
   - **Mechanism:** `CohereAsrV2ForConditionalGeneration` adds two lightweight timestamp heads directly on the encoder pass, emitting native word-level start/end timestamps (10 ms resolution) without an external CTC aligner. Officially also supports verbatim vs clean modes and forced alignment in Hugging Face `transformers`, and `anomalyco/transcribe.cpp` (`48a10063`) already implements `cohere_v2` native word timestamps in GGUF across Metal, Vulkan, CUDA, and CPU.
   - **Guarantee:** Native word and segment timestamps in 14 languages including Japanese, Korean, Mandarin, Arabic, and Vietnamese (major win for multilingual/VTuber streams where Parakeet v3 only covers European languages).
   - **Caveats:**
     - **35-second window cap:** Must chunk long audio into <= 35 s quiet-cut windows; feeding much longer clips degrades attention or triggers repetition loops.
     - **Trailing silence looping:** HEX explicitly guards against Cohere Transcribe 2 looping to its 512-token generation cap on trailing silence (`gguf_session.rs:948-972`). Running Silero VAD before every chunk and skipping non-speech windows is mandatory for multi-hour VODs.
     - **No vocabulary bias slot:** Unlike Parakeet's transducer bias or Whisper's prompt, `cohere_v2` currently has `VocabularySlot::None` in HEX; custom streamer/game terminology requires post-pass spelling correction if desired (which must preserve original word timestamps).
4. **Cross-Chunk Timestamp Invariants (Mandatory for CliptIt Studio):**
   - Never estimate word timestamps from segment interpolation or character ratios. Expose explicit `timestamp_granularity: "word" | "segment" | "none"` metadata in the transcript store.
   - Anchor every chunk strictly by its **exact cumulative 16 kHz sample index** `chunk_start_sample_16k`, computing `offset_ms = (chunk_start_sample_16k * 1000) / 16_000` (using `u128`/`i64` arithmetic so a 24-hour stream = 1.38e9 samples never overflows or drifts).
   - Clamp every word/segment returned from a chunk to `[0, chunk_audio_ms]` BEFORE adding `offset_ms` so trailing silence padding never pushes a word into the next chunk's timeline.
   - Enforce monotonicity across chunk boundaries (`next.start_ms = next.start_ms.max(prev.end_ms)` only if overlap/rounding produces a 1-2 ms inversion, while logging anomalies).
   - **Default Model Recommendation:**
     - Default fast multilingual + word-timed model: **Cohere Transcribe 2.0 Nano** (528 MB, Apache-2.0, 14 languages including JP/KR/ZH + EN, native word timestamps, ~110x RT on Apple Silicon Metal / ~31x Vulkan).
     - Default English/European high-throughput option: **Parakeet TDT 0.6B v3** (740 MB, CC-BY-4.0, 25 European languages, native word timestamps, immune to seq2seq hallucination loops).
     - High-accuracy multilingual option: **Cohere Transcribe 2.0** (2.35 GB, Apache-2.0, 14 languages, lowest WER).

---

## 5. Practical Integration Approach

### 5.1 Recommended Rust Workspace Architecture

Structure CliptIt Studio as a multi-crate Cargo workspace so the command core, media/ML pipelines, CLI/headless daemon, and Rune GUI stay decoupled and independently testable:

```text
cliptit-studio/
  Cargo.toml                 # workspace root + Rune [patch.crates-io] + transcribe.cpp patch
  crates/
    cliptit-core/            # Project model, Timeline/Clip/Marker/Transcript/Chat/Engagement/YAMNet
                             # schemas, SQLite+FTS5 store, Command enum + Dispatcher + Undo stack,
                             # ScriptingApiSpec (JSON schema generator)
    cliptit-media/           # Streaming audio decode (symphonia+opuscule), resampler (rubato),
                             # single-pass PCM fan-out, WaveformMipmap builder, FFmpeg clip export
                             # & probe sidecar, yt-dlp / TwitchDownloaderCLI / chat_downloader
                             # ingestion adapters + unified chat JSON normalizer
    cliptit-asr/             # HEX-inspired GGUF engine over transcribe-cpp (Parakeet v2/v3,
                             # Cohere 2 / 2 Nano, Silero VAD v6.2), model manager with SHA-256
                             # verification, quiet-cut chunking with exact sample offsets,
                             # checkpointed resumable multi-hour transcription jobs
    cliptit-yamnet/          # Pure-Rust 16 kHz log-mel STFT frontend (rustfft, 25ms/10ms, 64 mels,
                             # 96x64 patches @ 0.48s hop) + ONNX inference (tract-onnx or ort)
                             # + 521-class -> semantic color bucket reducer
    cliptit-api/             # Opt-in loopback HTTP/1.1 + SSE server (127.0.0.1:0, ephemeral
                             # bearer token, Host validation, zero CORS, command dispatch)
    cliptit-app/             # Single binary: CLI parser (--headless, --scripting-api, --api,
                             # --rune-tooling), headless job/daemon runner, and Rune NLE GUI
```

### 5.2 Realistic Multi-Hour Streaming Pipeline (4-12 Hour VODs)

A 10-hour 1080p60 VOD is ~20-40 GB on disk; its decoded 16 kHz mono `f32` PCM would be **2.3 GB** in RAM if materialized all at once, and 48 kHz stereo `f32` would be **13.8 GB**. Therefore, **zero whole-file PCM buffers are permitted**.

Recommended single-pass streaming analysis pipeline:

1. **Audio Extraction / Decode Stream:**
   - Open the VOD directly with `symphonia` + `opuscule` (for MP4/M4A/WebM/MKV/Opus/AAC) or stream `ffmpeg -i <vod> -vn -ac 1 -ar 16000 -f f32le pipe:1` as fallback for unsupported codecs/containers (e.g., broken HLS `.ts` / weird AAC profiles).
   - Read in fixed ~85 ms blocks (4,096 source frames) and resample once to canonical **16 kHz mono `f32`** via `rubato` (keeping a single monotonic `u64` sample cursor `emitted_samples_16k`).
2. **Bounded Fan-Out (Single Pass Over Disk):**
   - **Stage A -- Waveform Mipmap (Fast, ~5-15 s for 10 hr):** Feed samples directly into a streaming `WaveformMipmap` pyramid (256 samples/bin base = 16 ms at 16 kHz, 16 levels). For a 10-hour VOD, level 0 has 2.25M bins * 12 bytes = ~27 MB on disk/RAM (easily memory-mapped or chunked in a binary `.waveform` cache file).
   - **Stage B -- YAMNet Audio Classification (Fast on CPU, ~30-90 s for 10 hr):** Accumulate 10 ms STFT frames (160 samples, 400-sample periodic Hann window, 512-point FFT -> 64 mel bands 125-7500 Hz -> `ln(mel + 0.001)`). Every 48 frames (0.48 s hop), form a `[96, 64]` patch (0.96 s window) and batch 32-64 patches (~15-30 s of audio) through MobileNetV1 ONNX. For a 10-hour VOD there are 75,000 hops; storing top-1 semantic bucket (`u8`), confidence (`u8`), and top-3 AudioSet class IDs (`[u16; 3]`) takes **< 1 MB** total!
   - **Stage C -- Silero VAD + Quiet-Cut ASR Chunks (GPU-accelerated, ~5-20 min for 10 hr depending on model/GPU):**
     - Accumulate into a rolling `PieceBuffer` capped at `<= 30 s` (or `<= 35 s` for Cohere v2), tracking `piece_start_sample_16k`.
     - Cut at `quiet_cut()` (quietest 100 ms in the last 5 s of the window).
     - Run Silero VAD v6.2 on the piece; skip chunks with zero detected speech (crucial for long BRB screens, intros, and Cohere/Whisper hallucination prevention).
     - Run `OfflineGgufSession` (recreating session per chunk as HEX does so scratch RAM stays flat at ~1-3 GB).
     - Clamp returned word/segment times to `[0, piece_duration_ms]`, add `piece_start_sample_16k * 1000 / 16_000`, and **commit each chunk transactionally to SQLite** so a crash or user cancellation at hour 7 resumes cleanly at hour 7 without redoing prior work.
3. **Storage & Search (SQLite + FTS5):**
   - Store project metadata, timeline clips/markers, normalized chat messages, engagement bins (1 s / 5 s / 15 s), transcript segments, and transcript words in a single project SQLite database (`project.cliptit.sqlite`, WAL mode).
   - Index transcript segments and chat messages in **SQLite FTS5** (`porter unicode61` tokenizer + prefix index) for sub-10 ms full-text search across 10-hour transcripts and 500,000+ chat messages, with exact click-to-seek `start_ms` / `end_ms`.
   - Keep large dense binary pyramids (waveform mipmaps, YAMNet hop arrays, thumbnail sprite cache) as sidecar binary files inside the project folder so SQLite stays lean and fast.

### 5.3 YAMNet Waveform Coloring Approach

- **Why split the frontend from the ONNX graph:** Official TensorFlow YAMNet embeds `tf.signal.stft` and `tf.signal.linear_to_mel_weight_matrix`. Many ONNX exports fail in pure-Rust `tract-onnx` due to unsupported `STFT`/`DFT` ops, and `ort` requires bundling/downloading ONNX Runtime shared libraries (~30-80 MB per platform).
- **Recommended implementation:**
  - Compute the exact YAMNet log-mel spectrogram in pure Rust (`rustfft` + precomputed 64-bin HTK mel matrix, 125-7500 Hz, 400-sample Hann window, 160-sample hop, `log(x + 0.001)`, 96x64 patches at 48-frame / 0.48 s hop). Verify numerical parity (`max abs diff < 1e-4`) against official TensorFlow YAMNet on a reference test WAV.
  - Export/pin a **frontend-free MobileNetV1 YAMNet ONNX** accepting `[N, 1, 96, 64]` (or `[N, 96, 64, 1]`) and outputting `[N, 521]` scores.
  - Run inference with **`tract-onnx`** (pure Rust, MIT/Apache-2.0, zero C++/DLL packaging burden, already battle-tested in HEX's dependency tree!) with an optional `ort` backend behind a Cargo feature if GPU acceleration is ever needed.
- **Semantic Color Palette Mapping (521 AudioSet classes -> 6-8 readable NLE colors):**
  - Speech / Narration / Conversation -> Blue/Cyan
  - Laughter / Giggle / Chuckle / Crying / Screaming / Cheering -> Warm Amber / Orange / Red (high clip-worthiness!)
  - Music / Singing / Instruments -> Purple / Magenta
  - Applause / Crowd / Clapping -> Teal / Green
  - Game / Impact / Explosion / Siren / Alarm -> Bright Coral / Yellow
  - Silence / Ambient / Static / Noise -> Muted Slate / Gray
  - Store both the rolled-up semantic category and top-K raw AudioSet class IDs per 0.48 s hop so users can customize color rules or filter by specific sounds (e.g., "jump to all Laughter > 0.5") without re-running inference.

### 5.4 YouTube and Twitch VOD + Chat Downloads and Engagement Graphs

- **Adapter Architecture (Subprocess Wrappers, Not Hardcoded Scrapers):**
  - **YouTube VOD:** `yt-dlp` (`-f` best video+audio up to user cap, `--write-info-json`, `--newline --progress-template` for structured progress).
  - **YouTube Live Chat Replay:** `yt-dlp --skip-download --write-subs --sub-langs live_chat` -> produces `<id>.live_chat.json` (NDJSON of `replayChatItemAction` items with `videoOffsetTimeMsec`, author, text, superchat/membership metadata). Fallback: `chat_downloader` if needed.
  - **Twitch VOD:** `yt-dlp` (HLS VOD download with `--concurrent-fragments` and `ffmpeg` remux) or `TwitchDownloaderCLI videodownload`.
  - **Twitch VOD Chat:** `TwitchDownloaderCLI chatdownload --id <vod_id> -o chat.json` (fast, handles Twitch GQL pagination, preserves `content_offset_seconds`, emotes, badges, user colors), with `chat_downloader` as secondary fallback when `TwitchDownloaderCLI` is not installed.
  - **Capability Detection:** At startup and in `--scripting-api`, probe `PATH` (and an app-managed tools directory) for `yt-dlp`, `ffmpeg`, `TwitchDownloaderCLI`, and `chat_downloader`, reporting clear install instructions and disabling only unavailable providers.
- **Unified Chat Event & Engagement Graph Engine:**
  - Normalize YouTube and Twitch chat JSON into a single compact schema: `{ offset_ms: i64, author_hash: u64, author_name: String, text: String, emote_count: u16, is_highlight: bool, donation_cents: u32 }`.
  - Compute multi-resolution time-series engagement bins (e.g., 1 s base bins, rollups at 5 s, 15 s, 60 s):
    - `chat_msgs_per_sec` (total messages / bin),
    - `unique_chatters` (deduplicated authors / bin),
    - `emote_density` / `laugh_hype_score` (configurable regex/emote list: LUL, KEKW, OMEGALUL, POG, W, grass/www, etc.),
    - `audio_rms_db` and `yamnet_excitement_score` (weighted sum of Laughter, Cheering, Screaming, Applause probabilities),
    - `composite_engagement_zscore` (rolling z-score combining normalized chat velocity + audio/YAMNet excitement) to auto-suggest candidate clip markers!

### 5.5 Native Rune NLE Layout

Use Rune's built-in studio building blocks to construct a classic NLE layout:

- **Workspace Shell:** `rune_headless::dock::DockLayout` (serialized to project/user preferences) with four default docked panels:
  1. **Top-Left -- Media Bin & Sources / Jobs:** Imported VODs, YouTube/Twitch download queue, model/analysis status.
  2. **Top-Center -- Program Monitor (`rune_media::Player` + `NativeSurface`):** Zero-copy video preview, transport controls (J/K/L shuttle, frame step, I/O in/out points, timecode readout), optional caption overlay from timed transcript.
  3. **Top-Right -- Timed Searchable Transcript & Chat Panel:** `El::virtual_rows` with `rune::Latest` FTS5 search bar, active-word highlight synced to `Player::time` via `Live` updates, click-to-seek, text-range selection -> "Create Clip / Marker", optional synchronized chat stream tab.
  4. **Bottom (Full Width) -- Multi-Track NLE Timeline & Signal Lanes:**
     - Synchronized `TimelineViewport` (`scroll_frame`, `px_per_frame`, `playhead`, `in_out_range`) driving:
       - Top strip: Time ruler + candidate clip markers (`rune_kit_core::timeline::paint::build_ruler_shape`),
       - Signal Lane 1: **Activity / Engagement Graph** (custom `LiveShape` area/line curve showing chat velocity + composite spikes with hover tooltip and peak markers),
       - Signal Lane 2: **YAMNet-Colored Waveform** (custom `LiveShape` reading the appropriate `WaveformMipmap` level for the current `px_per_frame` and coloring each vertical peak/RMS bar by the overlapping 0.48 s YAMNet semantic bucket),
       - Edit Tracks (`Timeline`): Video/audio clip segments, cut/trim/ripple edits, subclip ranges ready for export.

### 5.6 Shared Scriptable Command Core, `--scripting-api`, `--headless`, and Opt-In Loopback API

Every state mutation and query across GUI, CLI, headless batch runs, and HTTP passes through ONE typed command bus in `cliptit-core`:

```rust
pub struct CommandEnvelope {
    pub id: Option<String>,
    pub command: String,          // e.g. "project.open", "timeline.seek", "transcript.search", "clip.export"
    pub args: serde_json::Value,  // validated against serde/schemars schema
}
```

- **Single Source of Truth (`CommandRegistry`):**
  - Each command registers its name, category, summary, JSON Schema for params/result, whether it mutates undoable state, and whether it runs synchronously or returns a `job_id` (with SSE/stream progress events).
  - GUI buttons, keyboard shortcuts, timeline drag commits, CLI subcommands, and HTTP API requests all invoke `CommandRegistry::dispatch(...)`. There are no GUI-only hidden mutations.
- **`--scripting-api` Discovery to Stdout:**
  - Running `cliptit-studio --scripting-api` prints a single versioned JSON document to `stdout` and exits `0` immediately (never creates a window, never loads GPU, never loads ASR models):
    - `schemaVersion`, `appVersion`, `protocol` (`http+json` + `sse`),
    - `auth` contract (`Authorization: Bearer <ephemeral_token>`, loopback-only, no CORS),
    - `flags` (`--headless`, `--api`, `--api-port`, `--scripting-api`),
    - `commands` (full catalog with JSON Schemas for arguments, return values, and error codes),
    - `events` (SSE event schemas for job progress, playhead updates, transcript updates),
    - `capabilities` (detected local tools: `yt-dlp`, `ffmpeg`, `TwitchDownloaderCLI`, available GPU backend, installed ASR/YAMNet models).
- **`--headless` Mode:**
  - Runs the full `cliptit-core` + `cliptit-media` + `cliptit-asr` + `cliptit-yamnet` engine with **zero Rune window/GPU initialization** (works over SSH and in CI).
  - Supports both one-shot command execution (`cliptit-studio --headless --exec <cmd.json>` or CLI subcommands) and long-running daemon mode (`cliptit-studio --headless --api`), emitting one ready JSON line to stdout:
    `{"type":"ready","url":"http://127.0.0.1:<port>","token":"<ephemeral>","apiVersion":"1","pid":<pid>}`
  - Supports `--stdin-lease` (following HEX's embedded pattern): exits cleanly on stdin EOF so parent agents/scripts never orphan background processes.
- **Opt-In Loopback API Security Contract:**
  - **Off by default** in GUI mode. Enabled only via explicit `--api` CLI flag or an explicit user toggle in Settings.
  - Binds strictly to `127.0.0.1:0` (or explicit loopback port if requested; reject non-loopback bind addresses).
  - Generates a fresh 256-bit random bearer token per session via `getrandom`, compared in constant time.
  - Validates `Host` header is `127.0.0.1[:port]` or `localhost[:port]` (blocks DNS rebinding from browsers).
  - Sends **zero CORS headers** (`Access-Control-Allow-Origin` is never set), plus `Cache-Control: no-store` and `X-Content-Type-Options: nosniff`.
  - Prints connection info (`url` + `token`) to stdout on `--api` launch (or writes an owner-only `0600` runtime file ONLY if `--api-discovery-file <path>` is explicitly passed, cleaned up via `Drop` lease).

---

## 6. Licenses and Compliance Matrix

| Component | License | Obligations / Compatibility Notes |
| --- | --- | --- |
| Rune (`anomalyco/rune`) | MIT | Permissive; keep copyright/notice and Rune `THIRD_PARTY_NOTICES.md` (Chromium cursor PNGs BSD-3-Clause; if `math` feature enabled: KaTeX OFL-1.1 -- disable `math` feature to keep clean). |
| HEX (`anomalyco/hex`) (reference/patterns) | MIT | Permissive; keep attribution if any code is adapted. |
| `transcribe.cpp` (`anomalyco/transcribe.cpp`) | MIT | Statically links `ggml` (MIT), Silero VAD runtime (MIT), `miniz` (MIT). |
| Cohere Transcribe 2.0 & 2.0 Nano | **Apache 2.0** | Commercial-friendly, permissive; downloaded on demand (do not bundle weights in app binary); include NOTICE/attribution. |
| NVIDIA Parakeet TDT 0.6B v2 & v3 | **CC BY 4.0** | Commercial-friendly with attribution and modification notice (GGUF conversion by `handy-computer`); downloaded on demand. |
| NVIDIA Parakeet Unified English 0.6B | **NVIDIA Open Model License** | Non-standard open-weight license; review terms carefully before making it a default; safer as an opt-in catalog entry rather than default. |
| Silero VAD v6.2 | MIT | Permissive; downloaded on demand as GGUF. |
| YAMNet code & weights (Google) | **Apache 2.0** | Permissive; include license and attribution. |
| AudioSet ontology / class labels (`yamnet_class_map.csv`) | **CC BY 4.0** | Attribution required when shipping the 521-class label CSV. |
| `tract-onnx` / `tract-linalg` | MIT OR Apache-2.0 | Permissive pure-Rust inference. |
| `ort` (if used) | MIT OR Apache-2.0 (wraps ONNX Runtime MIT) | Permissive, but dynamic/static native binary distribution adds complexity. |
| `symphonia` + `opuscule` | **MPL-2.0** | Weak file-level copyleft; compatible with MIT/Apache Rust binaries provided crate notices/source links are preserved (see HEX `THIRD_PARTY_NOTICES.md`). |
| `rusqlite` (bundled SQLite) | MIT / Public Domain | Permissive. |
| `yt-dlp` | Unlicense | Invoked as external CLI subprocess. |
| `TwitchDownloaderCLI` | MIT | Invoked as external CLI subprocess. |
| `chat_downloader` | MIT | Invoked as external CLI subprocess. |
| `ffmpeg` | **LGPL-2.1+ or GPL-2+/GPL-3+** (depends on build flags such as `libx264`/`libx265`) | **CRITICAL:** Invoke ONLY as an external CLI process (`std::process::Command`), never link `libav*` into the Rust binary, to avoid GPL viral contamination and patent/codec redistribution liability. |

---

## 7. Key Risks and Mitigations

| Risk | Severity | Impact | Mitigation |
| --- | --- | --- | --- |
| **Rune API churn (pre-release `dev`)** | High | Breaking UI/crate API changes or `[patch.crates-io]` mismatches when bumping Rune. | Pin a single exact Rune `dev` SHA (`6aa5403a`), verify pins with Rune's `scripts/check_rune_pins.py`, isolate Rune views in `cliptit-app` so `cliptit-core` has zero Rune dependency. |
| **C++/GPU build complexity of `transcribe.cpp`** | High | Requires CMake + C++ toolchain + Metal (macOS) / Vulkan SDK (Linux/Windows); long clean compile times. | Isolate `transcribe-cpp` in `cliptit-asr` behind an `AsrEngine` trait with a fast mock/fixture engine for CI unit tests; mirror HEX's `.cargo/config.toml` Vulkan shader flags and `dev` profile `debug = "line-tables-only"`. |
| **Multi-hour OOM or timestamp drift** | High | Loading 6-12 hr PCM into RAM crashes or stalls; dropping/skipping silent chunks without exact sample offsets shifts all later words. | Stream PCM in ~85 ms blocks; track exact cumulative `u64` 16 kHz sample offsets; drop/recreate `transcribe_cpp::Session` every chunk; checkpoint chunks into SQLite WAL. |
| **Cohere 2 silence hallucination / 35 s cap** | Medium-High | Feeding >35 s or pure-silence chunks causes repetition loops or 512-token truncation. | Gate every chunk with Silero VAD v6.2; enforce <= 35 s `quiet_cut` chunks for `cohere_v2`; salvage partial outputs on `OutputRepetition`/`OutputTruncated` as HEX does. |
| **YouTube / Twitch scraping breakage & ToS** | High | Upstream InnerTube/Twitch GQL/PO-token/DRM changes frequently break downloads; user-agent/cookie issues. | Keep downloaders as pluggable external CLI adapters (`yt-dlp`, `TwitchDownloaderCLI`, `chat_downloader`) rather than compiled-in scrapers; also support local file import (MP4/MKV/WAV + JSON chat) as a first-class offline path so the NLE never depends on network scraping. |
| **YAMNet ONNX operator incompatibility** | Medium | Raw-waveform `yamnet.onnx` exports containing `STFT`/`DFT` fail in `tract-onnx`. | Implement deterministic 16 kHz log-mel STFT in pure Rust (`rustfft`) and run only the MobileNetV1 CNN graph in `tract-onnx`, unit-tested against reference TensorFlow YAMNet outputs. |
| **Cross-platform video codec gaps in `rune-media`** | Medium | macOS AVFoundation does not natively play WebM/VP9/AV1 or MKV containers commonly downloaded from YouTube (`yt-dlp` often fetches WebM/Opus). | Default `yt-dlp` format selector to H.264/MP4 (`bestvideo[vcodec^=avc1]+bestaudio[acodec^=mp4a]/mp4`) or fast-remux/transcode proxy via `ffmpeg` subprocess; keep audio analysis on `symphonia`+`opuscule` which reads WebM/MKV/Opus natively. |
| **Localhost API exposure / DNS rebinding** | Medium | Malicious web page hitting `127.0.0.1` to invoke commands or read files. | Opt-in only, bind `127.0.0.1:0`, 256-bit `getrandom` bearer token with constant-time compare, strict `Host` header check, zero CORS headers, strict path/body limits. |
| **Debug build disk/RAM bloat** | Medium | Full debug info on Rune + `transcribe.cpp` uses ~18-23 GB RAM/disk per worktree (documented in both Rune and HEX `Cargo.toml`). | Set `[profile.dev] debug = "line-tables-only"` and `[profile.dev.package."*"] debug = false` from day one. |

---

## 8. Bounded Runnable First Milestone (M1) and Explicit Gaps

### 8.1 Bounded Runnable First Milestone (M1: "Offline Local VOD Ingest, Analysis, Search, NLE Shell, and Scriptable Core")

M1 should be end-to-end runnable, verifiable both headlessly and in a native Rune window, without blocking on flaky third-party downloaders or full export polish:

1. **Workspace & Rune Bootstrap:**
   - Cargo workspace pinned to Rune `6aa5403addb5a41bc521a2ec8248a07d9ca768ec` (with exact 5-crate `[patch.crates-io]`) and `anomalyco/transcribe.cpp` `48a100638f108a5c65ebce08658fb05a08cdf000` (feature-gated or modularized in `cliptit-asr`).
   - Verified `cargo check` and `cargo test` on Apple Silicon macOS.
2. **Shared Command Core + CLI Discovery + Headless + Opt-In Loopback API:**
   - `cliptit-core` defines `Project`, `Timeline`, `Transcript` (words + segments), `WaveformMipmap`, `YamnetTrack`, `EngagementTrack`, `CommandRegistry`, and SQLite+FTS5 persistence.
   - `cliptit-studio --scripting-api` prints complete versioned JSON command/event/capability schema to stdout and exits `0`.
   - `cliptit-studio --headless` executes commands and optionally runs `--api` (opt-in loopback `127.0.0.1:0`, ephemeral bearer token, `Host` check, no CORS, ready-line JSON on stdout, `--stdin-lease`).
3. **Local Multi-Hour Streaming Audio Pipeline (No Network Required):**
   - Import any local MP4/MKV/WebM/WAV file via `media.import` command.
   - Single-pass streaming decode (`symphonia` + `opuscule` + `rubato`) producing:
     - `WaveformMipmap` cached to disk,
     - YAMNet 0.48 s hop semantic classifications via pure-Rust log-mel frontend + `tract-onnx` MobileNetV1 (with fixture fallback if model file is not yet downloaded),
     - Checkpointed, resumable, Silero-VAD-gated local ASR using `transcribe-cpp` (supporting **Cohere Transcribe 2.0 Nano** and **Parakeet TDT 0.6B v3** with verified SHA-256 download and native word-level timestamps anchored by exact cumulative 16 kHz sample offsets).
   - Import local YouTube `.live_chat.json` or Twitch `.json` chat dump via `chat.import` to generate 1 s / 5 s engagement bins and composite peak markers.
4. **Native Rune NLE UI (Minimum Usable Studio):**
   - `DockLayout` shell with:
     - Program monitor (`rune_media::Player` + play/pause/seek/shuttle),
     - Virtualized searchable timed transcript (`El::virtual_rows` + `rune::Latest` FTS5 query + active word highlight + click-to-seek),
     - Synchronized bottom timeline combining `rune_kit_core::timeline::Timeline` + custom `LiveShape` YAMNet-colored waveform lane + custom `LiveShape` activity/engagement curve lane + playhead & in/out range markers.
   - Headless Rune UI verification (`--snap` / `--tree`) in automated tests.

### 8.2 Explicitly Missing Functionality After M1 (Deferred to M2/M3)

The following items are **explicitly out of scope for M1** and tracked as subsequent milestones:

1. **M2 -- Live Network Ingest & Clip Export:**
   - Managed `yt-dlp` (YouTube/Twitch VOD + YouTube `live_chat`) and `TwitchDownloaderCLI` / `chat_downloader` (Twitch VOD chat) download jobs with pause/resume, cookie/auth profile passing, and automatic H.264/MP4 proxy remuxing for WebM/VP9/AV1 playback on macOS AVFoundation.
   - Subclip creation and `ffmpeg` subprocess rendering/export (stream-copy fast cut + re-encode frame-accurate cut + optional burned-in word-timed ASS/SRT captions + vertical 9:16 crop presets).
   - Video filmstrip thumbnails in timeline lanes via `rune_media::ThumbnailStripPool`.
2. **M3 -- Advanced NLE Editing & Intelligence:**
   - Multi-track audio mixing (`rune_media::MultiTrackMixer`), ripple/roll/slip clip editing wired to full export EDL/timeline serialization (OpenTimelineIO / FCPXML / Resolve XML export).
   - Speaker diarization (e.g., 3D-Speaker CAM++ ONNX as in HEX) and custom vocabulary / sound-alike post-correction preserving word timestamps.
   - Live/in-progress stream capture (recording while transcribing/analyzing) and customizable YAMNet class-to-color rule editor.
   - Cross-platform packaging/signing/notarization (Windows x64 Vulkan + Linux Vulkan/GStreamer + macOS universal/arm64 bundle) and automatic model mirror fallback.
3. **Known Upstream Gaps in Rune and HEX Requiring Custom Code in CliptIt Studio:**
   - Rune's `Timeline` widget lacks per-clip waveform and curve sub-renderers -> CliptIt Studio must build synchronized `LiveShape` waveform + engagement lanes.
   - HEX's `Pieces` streaming file decoder does not emit cumulative sample offsets or run timed multi-chunk file transcription -> CliptIt Studio must build its own sample-accurate streaming chunker and SQLite checkpoint store.
   - Neither Rune nor HEX includes YAMNet, chat parsers, engagement scoring, or VOD download orchestration -> all four are net-new crates/modules in CliptIt Studio.
