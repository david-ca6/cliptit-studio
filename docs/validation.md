# Validation record

Checked on 2026-12-10 on Apple silicon macOS with Rust 1.100.1 and the pinned Rune and transcribe.cpp revisions in the manifests.

## Final gate

`./scripts/check.sh` completed successfully after the source-table and review fixes:

- `cargo fmt --all --check`
- `cargo test --workspace`: 80 passed, 0 failed, 2 ignored
- `cargo clippy --workspace --all-targets -- -D warnings`
- `python3 -m unittest discover -s helpers -p 'test_*.py'`: 24 passed
- `cargo build --workspace`
- `python3 scripts/smoke_api.py`

The two ignored Rust tests are the real-helper integration test and the four-hour timeline benchmark. Both were also run explicitly during implementation. The benchmark ran in debug and release profiles; its data and limits are in [performance.md](performance.md).

The smoke test starts the compiled headless server with isolated settings. It verifies API opt-in, one discovery record, bearer authentication, Host and Origin checks, shared seek and search, real probe and waveform jobs, source-relative audio timing, project save/load, permanent settings, and clean shutdown. Its local four-second video has a delayed audio start, so the timing check does not rely on audio starting at zero.

The no-default-features build was also checked. Its dependency tree excludes Rune, winit, and wgpu, so headless use does not need the GUI stack.

## Native UI

Final captures use Rune's own `--snap` renderer. The synthetic workspace was inspected at 1480 x 940 and 1120 x 760. A separate H.264/AAC test recording was loaded into the native player and its decoded test pattern was inspected. This confirms local source loading and video rendering; it is not an audible playback or platform-codec test suite.

Runtime tests cover shared API and timeline seeks, exact word and message clicks, search filters, source-table geometry, long content, sparse rows, overlapping words, chat offsets, project replacement, follow visibility, wheel pause/resume, dialogs, keyboard input, and cache invalidation. The table retains source indices and original timing values.

Codex GPT-6.1-sol xhigh and Gemini 4 Neon high performed independent reviews. Kimi K3.1 Pro implemented the visual design and aligned source table. Review findings and their corrections are recorded in [review-resolution.md](review-resolution.md). The focused follow re-check found no P1 or P2 issue in the corrected behavior.

## Test limits

No production Parakeet, Cohere, or YAMNet weights were downloaded or run. Model tests use controlled backend responses. Native transcribe.cpp and its Metal path compile, but recognition quality, model memory use, and inference speed remain unverified.

Live YouTube and Twitch VOD downloads were not run by the automated suite. Acquisition adapters have tests with controlled provider responses, and proxy conversion has a real local media fixture. Replay chat adapters also have captured provider fixtures and opt-in live checks (`CLIPTIT_LIVE_PROVIDER_TESTS=1`), which passed on 2026-12-10 for available, empty, and unavailable replays on both providers. Provider behavior can still change.

The four-hour performance data uses synthetic content in Rune's headless runtime. It does not measure four hours of video decode, end-to-end model inference, or continuous cold pan/zoom. Other operating systems, signed installers, full multitrack editing, and clip export remain outside this validation.

ELI5 TL;DR: The editor, local media jobs, and script controls passed their checks. The final layout also passed visual inspection. Real speech models and live video sites still need separate tests.
