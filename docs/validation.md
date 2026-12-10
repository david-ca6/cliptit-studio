# Validation record

Checked on 2026-12-10 on Apple silicon macOS with Rust 1.100.1 and the pinned Rune and transcribe.cpp revisions in the manifests.

## Final gate

The combined integration tree passed these local checks:

- `cargo fmt --all --check`
- `cargo test --locked --workspace`: 143 passed, 0 failed, 3 ignored
- `cargo clippy --locked --workspace --all-targets -- -D warnings`
- `python3 -m unittest discover -s helpers -p 'test_*.py'`: 55 passed, 11 skipped
- The same Python suite in the configured Python 3.12 environment: 60 passed,
  6 skipped. This run includes five installed-provider-library fixture tests.
  The six skipped tests require an explicit live-provider opt-in.
- `cargo build --locked --workspace`: native Rune application and ASR helper
- `python3 scripts/smoke_api.py`: passed against the native build
- `cargo test --locked -p cliptit-core --test helper_integration -- --ignored`:
  1 real-helper test passed
- `cargo test --locked --workspace --no-default-features`: 104 passed,
  0 failed, 1 ignored
- `cargo clippy --locked --workspace --no-default-features --all-targets -- -D warnings`
- `cargo build --locked --workspace --no-default-features`
- `python3 scripts/smoke_api.py`: passed against the headless build

The three normally ignored Rust tests are the real-helper integration test and
the warm-frame and cold-pan/zoom four-hour timeline benchmarks. The real-helper
test ran explicitly in this integration. The benchmark results came from the
reviewed performance branch; this integration did not rerun them. Their data and
limits are in [performance.md](performance.md).

The smoke test starts the compiled headless server with isolated settings. It
verifies API opt-in, discovery, bearer authentication, Host and Origin checks,
shared seek and search, real probe and waveform jobs, source-relative audio
timing, local MKV proxy conversion, project save/load, successful batch save,
failed batch destination preservation, permanent settings, and clean shutdown.
Its local four-second video has a delayed audio start. The batch test derives
its expected waveform count from the saved proxy's source duration.

The headless dependency tree excludes Rune, winit, and wgpu. Local test logs
and the preserved native binary are under `artifacts/integration-validation/`
in the integration checkout. The optional ripwire structural audit reports
complexity and size growth across the integrated features; it is advisory and
is not recorded as a passing quality gate.

## Native UI

The combined native binary passed 47 checks through Rune's live native
inspection socket and the authenticated editor API. Ten transcript word clicks
landed on their exact model timestamps. The first decoder-synced advances were
3-33 ms after those targets. Native and API seeks, pause, playback rate, rewind,
and stopping at EOF passed. Local MKV proxy and delayed-audio fixtures also
played and stopped at their source ends without looping.

Real YAMNet Speech pixels matched the expected lane color within GPU rounding,
and Unknown remained in the accessible legend. Captures were inspected at
1480 x 940 and 1120 x 760. The source columns, decoded frame, highlighted word,
playhead, and timeline stayed aligned. Decoded PCM preserved the delayed-audio
fixture's leading silence. These checks use generated media; they do not
measure physical speaker output or recognition quality on real VTuber speech.
Evidence and the reusable harness are in
`artifacts/native-playback-validation/final-integrated/` in the primary checkout.

Runtime tests cover shared API and timeline seeks, exact word and message clicks, search filters, source-table geometry, long content, sparse rows, overlapping words, chat offsets, project replacement, follow visibility, wheel pause/resume, dialogs, keyboard input, and cache invalidation. The table retains source indices and original timing values.

Codex GPT-6.1-sol xhigh and Gemini 4 Neon high performed independent reviews. Kimi K3.1 Pro implemented the visual design and aligned source table. Review findings and their corrections are recorded in [review-resolution.md](review-resolution.md). The focused follow re-check found no P1 or P2 issue in the corrected behavior.

## Real local model and setup checks

The approved Parakeet v3 and Cohere 2 Nano GGUF files passed their pinned
SHA-256 checks. The Hugging Face CLI also verified Parakeet against its pinned
Hub revision. Existing Cohere 2 weights were used locally. No integration check
required another model download or a recording upload.

Separate real inference checks ran all three native Metal speech models through
the authenticated API on a 600000 ms generated English speech fixture. Each
returned 22 spans and 1963 native timed words. Imported spans and words matched
the helper artifacts exactly. Each model's word text and integer millisecond
times also matched its prior direct CLI run. These checks validate timestamp
preservation and import; they do not measure recognition accuracy on VTuber speech.

Real TensorFlow YAMNet returned 1255 bands on the same source, including an
`Unknown` band. All times stayed inside the source clock. Confidence values
passed their bounds and matched the helper artifact within f32 precision.
The API test checked stored labels and the UI color mapping. The separate
native playback checks above also inspected rendered classifier pixels.

All four API jobs showed live progress. Model loading stayed indeterminate.
Measured progress did not change `project_revision`; a successful result changed
it once. Cancelling actual Cohere inference after one chunk stopped both the
native helper and its FFmpeg child within 0.821 seconds. The project stayed
unchanged, and a later poll found no late import. The app then stopped cleanly
in 0.005 seconds without tracked owned processes.

Local evidence is in `artifacts/inference-api-validation/REPORT.md` and
`summary.json` in the primary checkout. `real-inference.cliptit.json` preserves
the saved project. The model measurements exclude total Metal, GPU, and
memory-map use; they do not establish total memory consumption.

The setup check works through the CLI, shared API command, and native Settings
control. Its tests verify missing-dependency reports without loading models,
preserved editor state, bounded diagnostic reads, and inference download consent
off by default. [Setup details](setup.md).

## Final review fixes

Concurrent project saves now serialize the project capture, file replacement,
and saved revision update. Media imports recheck replacement consent under the
commit lock. Media jobs recheck consent at registration and preserve jobs that
start after registration. Deterministic tests cover these interleavings.

Recovery writes count the complete JSON envelope and newline before rename.
Oversized output keeps the last readable snapshot. Project saves use the same
reader size limit. Actual Unix directory sync failures report an unconfirmed
replacement; they do not confirm a checkpoint or retire an orphan. Unsupported
directory sync uses the documented platform fallback. Listing does not remove
lock-only files. Orphan retirement checks the recovered generation and written
revision while holding the write gate and state lock.

The macOS CI cancellation test now avoids a second SIGKILL after its first
successful group kill. It still requires inherited-pipe EOF and a killed owner;
the change only removes redundant cleanup of an already-killed group.

The native setup check runs in a cancellable worker. Duplicate clicks reuse the
worker; results do not reopen a closed dialog. Quit and window drop stop the
helper process group. Slow-helper tests also exercise editor input and painting.

Complete local MP4 proxies no longer request a second faststart relocation pass.
The proxy regression checks the MP4 atom order on FFmpeg 9.0.1 and 9.1. The native
player also passed seek, playback, EOF, and decoded-signal checks on the revised
proxy. No physical speaker listening check was performed.

The final local logs are named `bot-all-fixes-check.log`,
`bot-fixes-headless.log`, `bot-fixes-venv.log`, and `bot-fixes-real-helper.log`
in the integration validation directory. The structural audit remains advisory:
it flags test scaffolding duplication, changed-file churn, and added recovery
and writer control flow. These reports are not a passing structural gate. The
focused race tests and full native and headless checks cover the changed paths.

## Provider checks

Separate live tests downloaded a small YouTube recording and a small Twitch
recording. Both returned H.264/AAC MP4 media and passed a complete FFmpeg decode.
The YouTube source was 19064 ms; the Twitch source was 30789 ms. These checks
establish access to those fixtures, not general replay availability.

Baseline replay-chat adapters failed on available YouTube and Twitch fixtures.
The production repair in replay-chat commit `d5a69c3` then passed six opt-in live
cases for available, empty, and unavailable replays. YouTube uses yt-dlp replay
pages; Twitch uses the metadata query hash maintained by yt-dlp. Exact source
offsets, author IDs, text, and emoji survived normalization. A full Twitch replay
returned 54575 messages. A separate bounded YouTube run reached about 60000
messages with a zero-byte raw chat file. Actual cancellation during metadata
extraction and replay download exited with code 130 in under two seconds.

The integration gate also runs captured-provider fixtures with the installed
libraries offline. Both GitHub jobs install the downloads extra for these
offline tests; live provider tests stay opt-in. Captured fixtures are labelled provider data. No fixture is
model inference. Live checks establish behavior for the selected fixtures on
2026-12-10; provider behavior and replay availability can change. The primary
checkout records baseline commands and failures in
`artifacts/provider-validation/REPORT.md`; PR #10 records the production repair
and its live checks.

Final review found a duplicate Twitch progress block in the merge that failed
at message 1000. The block was removed; `ChatStore` owns commits and progress.
A 2501-message regression and a real 1100-message Twitch download passed.
Recovery freshness now uses only staged artifacts for the current project,
with a source-switch regression. The setup check also requires yt-dlp for
replay chat, matching both repaired providers.

## Test limits

Model unit tests use controlled backend responses. The separate real runs above
establish local model execution, long-source chunking, progress, exact word-time
import, cancellation, and cleanup. Recognition quality on real streams, total
model memory consumption, and a general inference speed comparison remain
unverified.

An account billing or spending-capacity block prevented some initial GitHub
runs from starting. The user later made the repository public and authorized
standard Linux and macOS runners. Both automatic jobs now have a 15-minute
limit. Local native build and playback validation remains required. The
integration PR must stay unmerged until both GitHub checks pass and final
review is complete.

The four-hour performance data uses synthetic content in Rune's headless runtime. It does not measure four hours of video decode, end-to-end model inference, or continuous cold pan/zoom. Other operating systems, signed installers, full multitrack editing, and clip export remain outside this validation.

ELI5 TL;DR: The editor and its local tools have automated checks. The real
models also processed a ten-minute test recording and kept every word time.
Small live videos and repaired replay chat passed separate checks. The current
GitHub checks must pass before merge.
