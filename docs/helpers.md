# Optional media helpers

`helpers/cliptit_helper.py` is an executable Python adapter. Rust starts one
process for each explicit job. The helper never changes a project or controls
the UI. Importing the module does not load a model or start inference.

The base helper uses Python 3.11 or later and the standard library. Install
ffmpeg and ffprobe separately. The ML packages have their own Python, operating
system, and accelerator requirements. Python 3.12 is the tested environment
for the downloads and YAMNet extras. Set the application's helper Python path to that
environment's interpreter.

## Installation

Install only the extras you need, from the repository root:

```sh
python3.12 -m venv .venv
.venv/bin/python -m pip install './helpers[downloads]'
.venv/bin/python -m pip install './helpers[cohere]'
.venv/bin/python -m pip install './helpers[parakeet]'
.venv/bin/python -m pip install './helpers[yamnet]'
export CLIPTIT_PYTHON="$PWD/.venv/bin/python"
cargo run -p cliptit-studio -- --doctor
```

Each line after the environment command is optional. The helper does not run
pip, download an interpreter, or install missing packages. The `cohere` extra
pins the reviewed Transformers implementation because the official model cards
currently require Transformers main. Review the pin when you update the model.
NeMo is primarily intended for supported NVIDIA systems and Linux. A missing
or incompatible runtime returns a clear dependency or upstream error.

Weights are separate from package installation. For NeMo, provide an existing
local `.nemo` file as `model_path`. For Cohere, provide a local Hugging Face
model directory, or use an existing local Hugging Face cache. For YAMNet,
provide a local TensorFlow SavedModel directory. The helper rejects an absent
Parakeet or YAMNet model before it imports their runtime.

An inference request can set `allow_model_download: true` only after an explicit
user action. This permits the selected runtime to fetch its official model.
It does not upload the recording. The default is `false`. Cohere passes
`local_files_only: true` and `trust_remote_code: false` by default. There is no
automatic first-run inference or weight download.

The native UI starts each inference action with download consent off. Use its
separate **Allow this action to download missing model weights** control when
needed. Changing the action or speech model resets consent. Local GGUF files
use the native helper and do not need the large NeMo or Transformers extras.

The standalone `doctor` operation prints a JSON setup report:

```sh
.venv/bin/python helpers/cliptit_helper.py doctor --native-asr target/debug/cliptit-asr
```

It checks executable paths and package installation. It does not import model
libraries, load weights, run inference, or contact a provider. Core command
`check_setup` runs it with the application's selected helper configuration.
The YAMNet extra pins TF Hub 0.16.1 with setuptools below 82 because that Hub
release still imports `pkg_resources`. See [setup.md](setup.md) for the verified
environment and pinned model downloads.

## Invocation and protocol

Call the interpreter with an argument array. Do not interpolate these arguments
into a shell command.

```text
python3 helpers/cliptit_helper.py OPERATION --request /app/job/request.json --output /app/job/artifact.json
```

The request is one UTF-8 JSON object, at most 1 MiB:

```json
{
  "format_version": 1,
  "source_id": "active-project-source-id",
  "output_dir": "/absolute/app-owned/job-directory",
  "input_path": "/absolute/path/to/source.mp4"
}
```

Rust must create a new app-owned job directory. `output_dir` must exist. The
result must be a direct child of that directory and cannot be a symbolic link.
The process writes a temporary result, flushes it, then renames it to the
requested path. It does not choose paths from titles or provider metadata.
Rust owns cancellation, source fencing, result validation, and project mutation.

A successful artifact has this envelope:

```json
{"format_version":1,"kind":"waveform","source_id":"source-id","data":{}}
```

The process returns zero on success. On failure, it returns nonzero and writes
the error envelope when it has validated an output path:

```json
{
  "format_version": 1,
  "kind": "transcript",
  "source_id": "source-id",
  "error": {
    "code": "model_not_provisioned",
    "message": "Provide a local .nemo model_path, or explicitly allow a model download.",
    "details": null
  }
}
```

Error codes include `invalid_request`, `invalid_url`, `missing_dependency`,
`missing_program`, `model_not_provisioned`, `unsupported_runtime`,
`download_failed`, `unsupported_source`, `chat_unavailable`, `chat_provider_error`,
`chat_parse_failed`, `probe_failed`, `decode_failed`, `missing_audio`,
`missing_word_timestamps`, `invalid_word_timestamps`, and `cancelled`.
Preserve the code, message, and upstream details in the job error display.

Stdout is empty during an operation. Stderr contains JSON Lines with
`format_version: 1`, `helper: "ClipTit helper"`, and an `event` field. Events
include `started`, `progress`, `diagnostic`, `complete`, and `error`. Python and
native library logs are wrapped as diagnostic records. Help and argument usage
follow normal argparse CLI behavior. SIGTERM and SIGINT cancel the active
operation and stop its ffmpeg or yt-dlp children. On Unix, the helper also
stops provider descendants found through a `ps` argument array. Every child
inherits the helper's process group. Rust must create that group, send SIGTERM
to the helper first, then kill the entire group if the helper is blocked in
native model code. Child processes do not start separate sessions.

Progress records can contain `phase`, integer `processed_ms` (or the older
`decoded_ms`), `duration_ms`, `messages`, and `chunks_processed`. Phases are
`download`, `load_model`, `decode`, `transcribe`, `classify`, `chat`,
`playback_proxy`, and `finalize`. Missing source time means indeterminate work.
Loading a model never reports a percentage. Source time measures completed
work, not elapsed wall time. Core also accepts native ASR records with
`helper: "cliptit-asr"` and tolerates plain native library stderr.

Core keeps the last 32 KiB of diagnostics during and after the job. It parses
complete JSON lines up to 8 KiB. Invalid UTF-8, malformed JSON, unknown phases,
and oversized lines remain diagnostics and cannot break the job. Live updates
are coalesced at 250 ms intervals. Pipe readers do not wait for the UI or hold
the engine lock. Terminal updates publish the final diagnostic tail.

All source times use integer milliseconds. Ranges are half-open. Conversion
from provider seconds rounds to the nearest millisecond, with halves rounded
up. No operation creates word times by dividing a segment.

## Operations

| Operation | Required fields | Optional fields | Result kind |
| --- | --- | --- | --- |
| `probe-media` | `input_path` | none | `media` |
| `download-vod` | `url` | none | `media` |
| `download-chat` | `url`, `duration_ms` | `limit` | `chat` |
| `waveform` | `input_path` | `bucket_ms` | `waveform` |
| `transcribe` | `input_path` | `model`, `model_path`, `allow_model_download`, `language`, `chunk_ms`, `revision`, `device`, `transcript_mode` | `transcript` |
| `classify` | `input_path` | `model_path`, `allow_model_download`, `threshold` | `classifications` |

Every operation also requires the common request fields. Omit optional fields
instead of setting them to null, except `language`, which can be null for
automatic language detection.

### Probe and VOD acquisition

`probe-media` runs ffprobe on a local regular file. It returns:

```json
{"media_path":"/absolute/source.mp4","title":"source.mp4","duration_ms":3000,"synthetic":false}
```

It does not upload or modify the recording. Compatible H.264/AAC MP4 video
loads directly. Other local video formats, including MKV and WebM, use the
same managed playback conversion as VOD downloads. Nonzero container origins
also require a normalized proxy. The completed proxy stays in the durable job
directory at `output_dir/media/playback-proxy.mp4`. Conversion first writes to
a temporary sibling directory and publishes the completed file atomically.
Failed or cancelled conversions do not publish a partial proxy.

`playback_proxy` identifies conversion. `original_media_path`,
`original_source_start_seconds`, and `original_duration_ms` retain the input
details. `source_start_seconds` describes the playable file. The application
uses the playable file's duration; frame rounding can change its end by up to
100 ms, recorded in `proxy_duration_adjustment_ms`. A larger change fails.
The original input remains available at its existing path.

A source without a finite positive duration is rejected. ffmpeg and ffprobe
disable network input protocols. The application timeline starts at the
container origin and uses the source duration.
For Matroska and WebM, the reported container duration is an end timestamp,
so the helper subtracts the origin, including a negative origin. Other formats
use the reported duration as a length.
If container duration is absent, the helper uses the last timed audio or video
stream end relative to that origin.

`download-vod` uses yt-dlp as a subprocess, with an argument array and ignored
user configuration. It accepts YouTube `/watch`, `/live`, `/shorts`, `/embed`,
and `youtu.be` video URLs, plus `twitch.tv/videos/<numeric-id>` replay URLs.
The hostname allowlist is exact. Other hosts, URL credentials, explicit ports,
playlists, channel URLs, and non-HTTP schemes are rejected. Live streams are
filtered out. The format selector first requests H.264 video and AAC audio,
with MP4 merge output preferred. Its `mp4/mkv` merge list permits staging MKV
when fallback codecs cannot be muxed to MP4. The helper probes actual stream codec names and pixel
format after download. If the fallback is not native H.264/AAC MP4, it runs a
managed ffmpeg conversion with `libx264`, 8-bit `yuv420p`, and AAC. Conversion
reports `playback_proxy` progress. It preserves source timestamps through the
shared normalization policy and pads or trims to the source duration.
The AAC encoder uses `-aac_coder fast`. This avoids an FFmpeg 9.1 rate-control
loop on mono 48 kHz audio at 192 kb/s after silence. Proxy audio and PCM
analysis use the same leading-silence padding and internal-gap resampling.

A conversion that advances neither encoded frames nor output time for 120
seconds fails with `proxy_stalled`. The helper stops the conversion process
and its descendants. Repeated zero-time progress records do not reset this
deadline. There is no fixed limit on the total conversion time. Proxies keep
their MP4 index at the end. They are published only when complete and played
locally, so no faststart relocation pass is needed. This avoids treating a
healthy large-file rewrite as an encoding stall.

The completed playable file goes to `output_dir/media/source.mp4`. If conversion
was needed, the original remains at `output_dir/media/original.<extension>`.
The result includes `playback_proxy`, `original_media_path`,
`original_duration_ms`, and `original_source_start_seconds`. The job
must use a fresh directory. The result adds `provider_id` and `provider_url`
to the media fields above. The actual downloaded file is probed for its source
duration and start timestamp; `provider_duration_ms` keeps the provider's
duration separately. The playable file's probed duration is authoritative.
Video frame and AAC packet rounding can change its end by up to 100 ms; a larger duration
change fails conversion. `proxy_duration_adjustment_ms` records this delta.
No timestamp interpolation is used. The helper never
passes user cookies or helper arguments.

### Shared audio clock

All three audio adapters use the same streaming decoder. It retains FFmpeg
presentation timestamps with `-copyts`, subtracts the container start timestamp
with `asetpts`, then uses `aresample=16000:async=1:first_pts=0:min_hard_comp=0`.
This keeps positive audio offsets, fills timestamp gaps with silence, and
trims negative encoder delay. `apad` and `atrim=end_sample=<duration_ms*16>`
pad or trim the end to the same integer-millisecond source duration as the
application. The helper does not use `-start_at_zero`, because MPEG-TS input
can otherwise rebase to the selected audio stream instead of the container.
These filter arguments contain only validated numeric metadata.

For analysis jobs, the Rust engine supplies the active project's `duration_ms`.
The decoder uses that clock, including for a low-level `import_media` call
whose explicit duration differs from container metadata. It crops or pads the
decoded audio to that duration before waveform, transcription, or YAMNet work.
Standalone helper calls without that field use the probed container length.

### Replay chat

`download-chat` selects an adapter from the validated replay URL. Neither
adapter reads cookies, browser profiles, credentials, or configuration files,
and neither downloads media.

- YouTube uses the maintained yt-dlp `live_chat` JSON subtitle downloader
  in-process. Each replay page is normalized as it arrives. The raw chat file
  stays empty, and each page file is removed after it is read, so a long replay
  does not leave gigabytes of raw chat on disk. The time is the exact integer
  `replayChatItemAction.videoOffsetTimeMsec`. Text and paid messages keep the
  renderer `id`, `authorExternalChannelId`, and `authorName.simpleText`. Text
  joins `message.runs[].text`; an emoji run uses `emoji.shortcuts[0]`, or
  `emojiId` when it has no shortcut. Notices, tickers, and placeholders are
  counted in `ignored_provider_actions`. A video that is live or upcoming
  returns `unsupported_source`, because its chat would not end.
- Twitch uses chat-downloader 0.2.8 with two repairs. Its retired
  `VideoMetadata` persisted-query hash is replaced with the hash from the
  installed yt-dlp `TwitchBaseIE`. If that yt-dlp does not have the hash, the
  helper returns `missing_dependency` with the installed version. The comments
  query hash is unchanged. Retries are not interactive, use at most two
  attempts with a one-second wait, and every HTTP request has a 20-second
  timeout. The helper never passes chat-downloader `timeout`, because that
  option ends the whole replay after that many seconds.

Both adapters keep provider message IDs, author IDs, display names, and text.
They use the source-relative time, never the wall-clock timestamp. Negative
pre-roll entries and messages without a usable source time are skipped and
counted. A temporary SQLite table removes duplicate provider IDs and sorts by
source time without keeping all messages in RAM. `duration_ms` must be a
positive integer from the active source. Messages at or beyond that end are
skipped and counted in `skipped_outside_source`. Replay pages arrive in source
order, so retrieval stops after the first Twitch message, or the first whole
YouTube page, at or beyond that end.

```json
{
  "chat": [{"id":"provider-message-id","author":"provider-author-id","author_id":"provider-author-id","author_name":"Display name","text":"Hello","time_ms":1234,"source_time_seconds":"1.234"}],
  "message_count": 1,
  "skipped_without_source_time": 0,
  "duplicate_messages": 0,
  "skipped_outside_source": 0,
  "availability": "available",
  "limited": false,
  "provider_url": "https://www.twitch.tv/videos/123456789",
  "chat_delay_ms": 0,
  "synthetic": false,
  "provider": "twitch",
  "provider_messages": 1,
  "ignored_provider_actions": 0,
  "stop_reason": "complete",
  "limit_reached": false,
  "adapter": {"name": "chat-downloader", "version": "0.2.8", "yt_dlp_version": "2026.12.06", "video_metadata_query": "yt-dlp TwitchBaseIE"}
}
```

An empty successful response reports `outside_source` when source-end filtering
removed messages, `no_source_time` when messages have no usable source times,
or `empty_or_unavailable` when the provider returned no messages.

`provider_messages` counts chat messages that the provider returned, before
filtering. A replay that exists but has no messages completes with
`availability: "empty_or_unavailable"` and `provider_messages: 0`. Failures
use distinct codes. `chat_unavailable` means the provider has no replay chat
for the video: no YouTube `live_chat` track, a refused or removed video, or a
Twitch replay that is deleted or disabled. `chat_provider_error` means a
network, HTTP, or retry failure. `chat_parse_failed` means the provider
returned replay data that could not be parsed. Details keep the upstream text.

A `limit` from 1 to 10000000 bounds the number of unique, in-source messages
that are stored. Retrieval stops when it is reached. `limited` records that a
limit was set, `limit_reached` records that it stopped retrieval, and
`stop_reason` is `complete`, `limit`, or `source_end`. Progress records use
`phase: "chat"` every 1000 provider messages. Cancellation is checked for each
message and page, because yt-dlp wraps unexpected exceptions from a network
call and retries it. The helper does not apply chat delay to saved timestamps.

The `complete` diagnostic record retains availability, counts, the limit flag,
and a readable summary. Core exposes this metadata as `job.chat_result`, with
the imported count and `existing_chat_preserved`. An empty chat artifact keeps
existing chat and does not advance the project revision. A nonempty artifact
replaces chat after validation. The native inspector explains empty results,
skipped messages, duplicates, and limited retrieval.

### Waveform

`waveform` streams mono float PCM at 16000 Hz from ffmpeg. `bucket_ms` defaults
to 100 and must be from 10 to 60000. The helper computes minimum, maximum, and
RMS directly from samples. It clips out-of-range float samples to `[-1,1]` and
rejects non-finite samples. The result records `normalization: "clip_to_unit"`.

```json
{
  "sample_rate": 16000,
  "duration_ms": 3000,
  "peaks": [{"start_ms":0,"end_ms":100,"min":-0.125,"max":0.125,"rms":0.0884,"sample_count":1600}],
  "levels": [{"bucket_ms":100,"peaks":[]}],
  "normalization": "clip_to_unit",
  "synthetic": false
}
```

`peaks` is the complete base resolution. `levels` includes that base, then
resolutions ten times larger until the last level has at most 1024 buckets.
The example omits the repeated level peaks for space. Coarser RMS values use
sample counts, including the partial final bucket. Intermediate arrays are
stored on disk. Audio memory stays bounded by one bucket.

### Transcription

`model` is `parakeet-v3` (default), `cohere-transcribe-2`, or
`cohere-transcribe-2-nano`. The UI names `parakeet-tdt-0.6b-v3`,
`cohere-transcribe-2.0`, and `cohere-transcribe-2.0-nano`, plus their full
official model IDs, are accepted aliases. Default audio chunks are 30000 ms. `chunk_ms` accepts
1000 to 120000. Each chunk is a separate inference input. The helper adds the
chunk's exact source offset to the model's word times. Chunk boundaries can
split speech and reduce recognition quality. This initial adapter does not
claim seamless long-form boundary recovery.

Parakeet calls NeMo `ASRModel.restore_from()` for a local checkpoint, or
`from_pretrained()` only when model download is explicit. It calls
`transcribe(..., timestamps=True)` and reads `hypothesis.timestamp['word']`.
`device` is `cpu` (default), `cuda`, or `mps`; runtime support varies.
Float input for Cohere and YAMNet rejects non-finite samples and clips to
`[-1,1]`, using the same normalization as waveform generation.

Cohere uses the official native Transformers API:
`apply_transcription_request()`,
`generate(return_alignment_logits=True, do_sample=False, num_beams=1)`,
`decode(outputs.sequences)`, and `align_word_timestamps()` with the model's
alignment logits, attention mask, and audio chunk index. This yields real
model word times at 10 ms resolution. Chinese and Japanese use token times.
With automatic language detection, provenance says `word_or_token`.
`transcript_mode` is `verbatim` (default) or `clean`. Cohere chooses its device
through `device_map="auto"`. `revision` selects a Cohere model revision.

```json
{
  "spans": [{
    "id":"span-0","start_ms":980,"end_ms":1580,"text":"Their thermal",
    "words":[{"text":"Their","start_ms":980,"end_ms":1140,"model_start_seconds":"0.98","model_end_seconds":"1.14","chunk_offset_ms":0}]
  }],
  "duration_ms":3000,
  "provenance":{
    "model_id":"CohereLabs/cohere-transcribe-2.0-nano",
    "revision":"resolved-commit-or-local-or-upstream-default",
    "runtime":"transformers/version",
    "language":"en",
    "timestamp_granularity":"word",
    "generation_parameters":{"chunk_ms":30000,"sample_rate":16000,"timestamps":true},
    "synthetic":false
  }
}
```

The example abbreviates the word list and generation parameters. Each stored
word retains its original model seconds and chunk offset in the artifact, as
well as source-relative integer milliseconds. Zero-width upstream words are
kept. A final word can extend past its real chunk by at most one model frame:
80 ms for NeMo or 10 ms for Cohere. The helper clamps only that final tail to
the chunk end. It keeps the original seconds and adds `timestamp_correction`
to the artifact word. Provenance records `timestamp_correction_policy`, its
tolerance, and the count of corrected words. Larger overshoots, non-final
overshoots, invalid times, and overlapping words fail the job. Cohere also
returns `unaligned_words` and `alignment_error` per span. Those words are never
given invented times. Speech text with no usable word times fails clearly.

### YAMNet

`classify` loads the official `google/yamnet/1` SavedModel through TensorFlow
Hub. It receives normalized 16 kHz mono audio. The adapter keeps the model's
0.48 s frame origins across bounded 48 s advances, with enough overlap for
the STFT and 0.96 s model patches. It reads class names from the model asset.
All classes at or above `threshold` are retained, including overlaps.
`threshold` defaults to 0.3 and must be finite and between 0 and 1.

```json
{
  "bands":[{"id":"yamnet-0-0","start_ms":0,"end_ms":960,"class_name":"Speech","class_id":0,"confidence":0.8}],
  "duration_ms":3000,
  "provenance":{"model_id":"google/yamnet/1","runtime":"tensorflow/version","timestamp_granularity":"frame","generation_parameters":{"threshold":0.3,"sample_rate":16000}}
}
```

A frame without a class above the threshold gets `class_name: "Unknown"`,
`class_id: null`, and `confidence: 0.0`. This zero is an unknown-state marker,
not a model score. Final bands end at the decoded source end. A YAMNet class
is audio evidence, not a clip-quality rating. A submillisecond final frame that
rounds to a zero-width interval is omitted.

## Verification and current limits

Run the helper checks with:

```sh
python3.11 -m unittest discover -s helpers -p 'test_*.py' -v
python3.11 -m compileall -q helpers
```

Tests cover URL rejection, chat normalization, real timestamp preservation,
weighted waveform reduction, no-download defaults, mocked NeMo and Cohere
API contracts, mocked YAMNet chunk boundaries, JSON diagnostics, and error
status. The real smoke test uses ffmpeg to create a local three-second sine
wave, then runs ffprobe and waveform generation. This generated audio is test
data only. Further generated MP4 and MPEG-TS fixtures check delayed audio,
nonzero container starts, trailing silence, and an internal audio timestamp
gap. Their waveform times must match the source video clock.
The suite also tests H.264/AAC proxy arguments and a real local VP9/Opus proxy
conversion, final-word frame tails, finite model input, replay end filtering,
graceful descendant cleanup, and forced process-group cancellation while a
simulated model worker ignores SIGTERM. No live provider download is needed.

`helpers/test_chat_providers.py` checks both replay chat adapters with captured,
redacted provider responses in `helpers/fixtures`. See its README for their
source. The tests cover exact offsets, IDs, authors, emoji text, empty and
unavailable replays, limits, source end, error codes, the maintained Twitch
hash, and SIGTERM while a provider swallows the cancel exception. When yt-dlp
and chat-downloader are installed, the tests also run the installed yt-dlp
live chat downloader and chat-downloader parser on those fixtures offline.
Small public replay checks run only on request:

```sh
CLIPTIT_LIVE_PROVIDER_TESTS=1 .venv-helpers/bin/python -m unittest discover -s helpers -p 'test_chat_providers.py' -v
```

External VOD downloads and real model inference require their optional
packages, provider availability, local weights or an explicit weight download,
and suitable hardware. They have not been exercised by the offline smoke tests.
The live replay chat checks above passed on 2026-12-10 with yt-dlp 2026.12.06
and chat-downloader 0.2.8. Providers can change their responses at any time. The Rust importer can impose a project artifact size limit; very
large chat or inference artifacts can exceed it even though helper audio
decoding and result writing use bounded memory.

Official API references verified on 2026-12-10:

- [Parakeet v3 model card](https://huggingface.co/nvidia/parakeet-tdt-0.6b-v3)
- [Cohere Transcribe 2 model card](https://huggingface.co/CohereLabs/cohere-transcribe-2.0)
- [Cohere Transcribe 2 Nano model card](https://huggingface.co/CohereLabs/cohere-transcribe-2.0-nano)
- [Pinned Cohere processor source](https://github.com/huggingface/transformers/blob/4d435fb1f99593740a03a76a8a2f66d22edec7ab/src/transformers/models/cohere_asr_v2/processing_cohere_asr_v2.py)
- [TensorFlow YAMNet tutorial](https://www.tensorflow.org/hub/tutorials/yamnet)
- [YAMNet source parameters](https://github.com/tensorflow/models/blob/master/research/audioset/yamnet/params.py)
- [Chat Downloader Python usage](https://github.com/xenova/chat-downloader)
- [yt-dlp usage](https://github.com/yt-dlp/yt-dlp)
- [yt-dlp YouTube live chat downloader](https://github.com/yt-dlp/yt-dlp/blob/master/yt_dlp/downloader/youtube_live_chat.py)
- [FFmpeg timestamp resampling options](https://ffmpeg.org/ffmpeg-resampler.html#Resampler-Options)

ELI5 TL;DR: The Rust app starts one helper when you ask it to process a source.
The helper writes measured results to a JSON file. It keeps real chat and word
times, reads long audio in small pieces, and fetches model weights only when
you explicitly allow it.
