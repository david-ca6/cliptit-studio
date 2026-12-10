# Native Rust ASR (`cliptit-asr`)

`crates/cliptit-asr` provides a native Rust library and standalone helper binary (`cliptit-asr`) for on-device speech recognition with real model-native word timestamps. It wraps HEX's pinned `anomalyco/transcribe.cpp` (`0.6.0`, commit `48a100638f108a5c65ebce08658fb05a08cdf000`) and targets NVIDIA Parakeet and Cohere Transcribe 2 / 2 Nano GGUF models.

## Workspace Integration (for root `Cargo.toml`)

`crates/cliptit-asr` does not modify the root `Cargo.toml`. To integrate it into the workspace:

1. Add `"crates/cliptit-asr"` to `[workspace].members` in root `Cargo.toml`:

```toml
[workspace]
members = ["crates/cliptit-core", "crates/cliptit-studio", "crates/cliptit-asr"]
```

2. `crates/cliptit-asr/Cargo.toml` pins `transcribe-cpp` directly from git:

```toml
transcribe-cpp = { git = "https://github.com/anomalyco/transcribe.cpp", rev = "48a100638f108a5c65ebce08658fb05a08cdf000", default-features = false }
```

Because `bindings/rust/transcribe-cpp/Cargo.toml` inside `anomalyco/transcribe.cpp` references `transcribe-cpp-sys` and `transcribe-cpp-types` by relative path, Cargo resolves all three crates from the pinned commit without extra `[patch.crates-io]` entries. If another workspace crate later depends on `transcribe-cpp = "=0.6.0"`, add a root `[patch.crates-io]` block matching HEX:

```toml
[patch.crates-io]
transcribe-cpp = { git = "https://github.com/anomalyco/transcribe.cpp", rev = "48a100638f108a5c65ebce08658fb05a08cdf000" }
transcribe-cpp-sys = { git = "https://github.com/anomalyco/transcribe.cpp", rev = "48a100638f108a5c65ebce08658fb05a08cdf000" }
transcribe-cpp-types = { git = "https://github.com/anomalyco/transcribe.cpp", rev = "48a100638f108a5c65ebce08658fb05a08cdf000" }
```

3. Crate features on `cliptit-asr`:

- `default = ["metal"]`
- `metal`: enables Metal acceleration on macOS via `transcribe-cpp/metal`. On Linux and Windows, `transcribe-cpp/metal` is a no-op and `transcribe-cpp` builds with CPU fallback.
- `vulkan`: enables Vulkan acceleration via `transcribe-cpp/vulkan` (requires Vulkan SDK and glslc).
- `cuda`: enables CUDA acceleration via `transcribe-cpp/cuda`.
- Build pure CPU on macOS with `--no-default-features`.

4. Native build prerequisites:

- `cmake` and a C/C++17 toolchain (`clang++` on macOS, `g++`/`clang++` on Linux, MSVC on Windows) to compile `transcribe-cpp-sys` (`libtranscribe` + vendored `ggml`).
- `ffmpeg` and `ffprobe` on `PATH` (or sibling executables selected by `--ffmpeg <PATH>`) at runtime for media-to-PCM decoding. `ffmpeg` is executed only as an external child process with argument arrays; `libav*` is never linked.

## CLI Contract (`cliptit-asr`)

`cliptit-asr` runs explicit local transcription and writes one validated JSON helper artifact atomically to `--output`. It never downloads model weights or contacts the network.

### Required Arguments

```text
cliptit-asr \
  --input <MEDIA_PATH> \
  --model <LOCAL_GGUF_PATH> \
  --family <parakeet|cohere-transcribe-2|cohere-transcribe-2-nano> \
  --output <ARTIFACT_JSON_PATH> \
  --source-id <SOURCE_ID>
```

### Optional Arguments

- `--language <ISO|auto>`: Language hint (for example `en`, `ja`) or `auto` (default: `auto`).
- `--device <auto|gpu|cpu>`: Compute device preference (default: `auto`). `auto` prefers GPU/Metal when available and falls back to CPU if GPU loading fails. `cpu` initializes only the CPU backend.
- `--chunk-ms <1000..=30000>`: Maximum audio chunk duration in milliseconds (default: `30000`). Chunks are hard-bounded to `<= 30000` ms (`<= 480000` samples at 16 kHz).
- `--ffmpeg <PATH>`: Path to the `ffmpeg` binary (default: `ffmpeg`).
- `--source-duration-ms <MS>`: Optional exact editor clock. Audio is padded or trimmed to this duration before inference. The engine supplies its active source duration; standalone calls otherwise use container metadata.
- `--model-revision <REV>`: Optional revision string recorded verbatim in `data.provenance.revision`.
- `--list-models`: Print supported model families, pinned HEX GGUF references, and licenses, then exit `0`.
- `--help`, `-h`: Print usage and exit `0`.
- `--version`, `-V`: Print binary and `transcribe.cpp` version, then exit `0`.

### Model Family Enum Values

| Canonical `--family` | Accepted Aliases | Expected GGUF `general.architecture` | Notes |
| --- | --- | --- | --- |
| `parakeet` | `parakeet-v2`, `parakeet-v3`, `parakeet-tdt-0.6b-v2`, `parakeet-tdt-0.6b-v3`, `parakeet-unified-en` | `parakeet` | Native TDT word timestamps. Applies 400 ms trailing silence padding automatically when GGUF variant contains `unified-en`. |
| `cohere-transcribe-2` | `cohere2`, `cohere-v2`, `cohere-transcribe-2.0` | `cohere_v2` | Native encoder word timestamp heads (14 languages). Rejects `nano` variant GGUF files to avoid silent family mismatch. |
| `cohere-transcribe-2-nano` | `cohere2-nano`, `cohere-v2-nano`, `cohere-nano`, `cohere-transcribe-2.0-nano` | `cohere_v2` | Native encoder word timestamp heads (14 languages, 0.45B). Requires `nano` in GGUF variant when variant metadata is present. |

### Process Lifecycle, Diagnostics, and Cancellation

- All diagnostic messages and errors go to `stderr`. `stdout` is reserved for `--help`, `--version`, and `--list-models`.
- The CLI emits version 1 JSON Lines progress records on `stderr`, using `helper: "cliptit-asr"` and `event: "progress"`. The shared [helper progress contract](helpers.md) defines the fields. `load_model` has no measured source time. `decode` and `transcribe` report completed source milliseconds and `chunks_processed`; `finalize` marks artifact validation and writing. Plain native diagnostics can appear between records. Callers must not assume every stderr line is JSON.
- Library callers can use `transcribe_media_with_progress`, `transcribe_pcm_stream_with_progress`, or `run_and_write_with_progress` to receive `PipelineProgress` callbacks. Existing entry points stay silent. Callbacks run synchronously between pipeline operations, so callers must return promptly.
- Exit status `0` means the output artifact was validated and atomically renamed into place. Non-zero exit codes indicate validation failure, missing files, unsupported timestamps, decode failure, inference failure, or cancellation.
- Cancellation is supported both by terminating the `cliptit-asr` process (`SIGINT`/`SIGTERM` or process kill) and via library `CancelFlag`. A signal handler trips the shared cancellation flag and `transcribe_cpp::CancelToken`, and `FfmpegPcmStream::drop` kills and reaps the child `ffmpeg` process on every early return, error, or cancellation path.
- Output JSON is written to a sibling temporary file in the output directory, flushed with `sync_all`, and atomically renamed over `--output`. On error, the temporary file is removed.

## Helper Artifact JSON Schema

The output artifact matches `cliptit-core` (`crates/cliptit-core/src/model.rs` and `crates/cliptit-core/src/jobs.rs::TranscriptData`, which deserializes `data.spans` and `data.provenance`):

```json
{
  "format_version": 1,
  "kind": "transcript",
  "source_id": "source-123",
  "data": {
    "spans": [
      {
        "id": "seg-000001",
        "start_ms": 120,
        "end_ms": 1480,
        "text": "hello world",
        "words": [
          { "text": "hello", "start_ms": 120, "end_ms": 620 },
          { "text": "world", "start_ms": 640, "end_ms": 1480 }
        ]
      }
    ],
    "provenance": {
      "model_id": "parakeet-tdt-0.6b-v3",
      "revision": null,
      "runtime": "transcribe-cpp/0.6.0 (metal)",
      "language": "en",
      "timestamp_granularity": "word",
      "generation_parameters": {
        "model_family": "parakeet",
        "gguf_architecture": "parakeet",
        "gguf_variant": "tdt-0.6b-v3",
        "device": "Apple M4 Max",
        "sample_rate_hz": 16000,
        "chunk_max_ms": 30000,
        "effective_chunk_max_ms": 30000,
        "source_duration_ms": 30000,
        "total_samples_16k": 480000,
        "chunks_processed": 1,
        "requested_timestamp_level": "word",
        "native_max_timestamp_kind": "word",
        "model_file_bytes": 739508576
      }
    }
  }
}
```

Note on core protocol alignment: `crates/cliptit-core/src/jobs.rs` defines `TranscriptData { spans: Vec<TranscriptSpan>, provenance: Option<Provenance> }` for `kind == "transcript"`. `cliptit-asr` serializes `data.spans` (and accepts `transcript` as a serde alias on read) so `cliptit_core::Engine::import_artifact` consumes `cliptit-asr` outputs directly without modification.

### Timing and Validation Guarantees

1. **Native word timings only:** The backend validates `capabilities.max_timestamp_kind` supports `Word` (`TimestampKind::Word` or `TimestampKind::Token`) and runs every chunk with `RunOptions { timestamps: TimestampKind::Word, .. }`. If a model cannot produce native word timestamps, or returns non-empty text with zero native words, `cliptit-asr` fails with an error instead of fabricating timestamps.
2. **Exact sample-count chunking (`<= 30s`):** `ffmpeg` streams 16 kHz mono `f32le` PCM through `stdout`. A bounded streaming chunker partitions the PCM stream into contiguous chunks of at most `chunk_max_samples <= 480000` (30 s), using HEX's energy-based `quiet_cut` over the last 5 seconds of each window to avoid mid-word splits.
3. **Zero cumulative drift:** Each chunk carries its exact cumulative `u64` 16 kHz sample offset (`chunk_start_sample`). Millisecond offsets are derived directly from `chunk_start_sample` using 128-bit integer arithmetic (`(samples * 1000) / 16000`), never by summing rounded chunk durations.
4. **Padding and clamping:** Short trailing chunks are zero-padded to 1500 ms (24,000 samples) before inference, and Parakeet Unified English appends 400 ms (6,400 samples) of trailing silence. Every word and segment timestamp returned by `transcribe-cpp` is clamped to `[0, chunk_duration_ms]` before adding `chunk_start_ms`, so padding never shifts timestamps past real audio or into the next chunk.
5. **Core model invariants:** Every emitted `TranscriptSpan` satisfies `cliptit-core::Project::validate()`:
   - unique non-empty `id` (`seg-000001`, ...),
   - `0 <= start_ms < end_ms <= source_duration_ms`,
   - spans ordered by `start_ms`,
   - word starts monotonic and words inside their span (`span.start_ms <= word.start_ms <= word.end_ms <= span.end_ms`, `word.start_ms >= prev_word.start_ms`). Native overlaps and zero-width subwords are preserved without changing word times.
6. **Flat memory across multi-hour sources:** Like HEX's `OfflineGgufSession`, `TranscribeCppBackend` drops and recreates `transcribe_cpp::Session` after every chunk so `ggml` scheduler scratch buffers never accumulate over multi-hour streams.

## Pinned Reference Models (Informational Only, Never Auto-Downloaded)

Users download local GGUF weights explicitly and pass `--model <PATH>`:

- **Parakeet TDT 0.6B v2** (`parakeet` / `tdt-0.6b-v2`): `handy-computer/parakeet-tdt-0.6b-v2-gguf` @ `07cee0616125a08ef619729bb47f40ef747e4bc4` (`parakeet-tdt-0.6b-v2-Q8_0.gguf`, CC BY 4.0)
- **Parakeet TDT 0.6B v3** (`parakeet` / `tdt-0.6b-v3`): `handy-computer/parakeet-tdt-0.6b-v3-gguf` @ `85ac09ea12fc4b1112fa76810059364bc6adc9de` (`parakeet-tdt-0.6b-v3-Q8_0.gguf`, CC BY 4.0)
- **Parakeet Unified English 0.6B** (`parakeet` / `unified-en-0.6b`): `handy-computer/parakeet-unified-en-0.6b-gguf` @ `7e948f21b7bdbac698d3318db9d350f1096f3b6c` (`parakeet-unified-en-0.6b-Q8_0.gguf`, NVIDIA Open Model License)
- **Cohere Transcribe 2.0** (`cohere_v2` / `cohere-transcribe-2.0`): `handy-computer/cohere-transcribe-2.0-gguf` @ `c5ee570b152bafdede71a08da15a10526d889209` (`cohere-transcribe-2.0-Q8_0.gguf`, Apache 2.0)
- **Cohere Transcribe 2.0 Nano** (`cohere_v2` / `cohere-transcribe-2.0-nano`): `handy-computer/cohere-transcribe-2.0-nano-gguf` @ `e964315c3683c5c767418452ccce0819f455ac11` (`cohere-transcribe-2.0-nano-Q8_0.gguf`, Apache 2.0)

## Attribution and Licenses

- **HEX** (`https://github.com/anomalyco/hex`, MIT License): Chunking (`quiet_cut`), session rotation, trailing-silence padding, and the native `TimestampLevel` contract are adapted from HEX. CliptIt treats `OutputRepetition` and `OutputTruncated` as failed jobs. It does not save incomplete chunks as complete transcripts.
- **transcribe.cpp** (`https://github.com/anomalyco/transcribe.cpp`, MIT License) and vendored **ggml** (MIT License): Native GGUF ASR runtime.
- **Cohere Transcribe 2.0 & 2.0 Nano**: Apache License 2.0 (GGUF conversion by `handy-computer`).
- **NVIDIA Parakeet TDT 0.6B v2 & v3**: CC BY 4.0 (GGUF conversion by `handy-computer`).
- **NVIDIA Parakeet Unified English 0.6B**: NVIDIA Open Model License (GGUF conversion by `handy-computer`).
- **FFmpeg**: LGPL-2.1+ or GPL-2+/GPL-3+ depending on host build; invoked strictly as an external subprocess, never linked.

## Integration checks and limits

The native decoder probes the container origin and length with ffprobe, preserves leading and internal audio gaps, pads the tail, and trims to the shared source clock. Tests cover MP4, MPEG-TS, and WebM with shifted container timestamps. The native output validator rejects any nonempty segment without timed words. It preserves natural overlap between words.

Current tests use real local decode fixtures and a controlled ASR backend. No model weights were loaded during implementation. Recognition accuracy, device performance, and inference cancellation with production weights still need verification.
