# Review corrections

Codex GPT-6.1-sol xhigh and Gemini 4 Neon high reviewed the implementation independently. Their original reports describe earlier working-tree snapshots. Line numbers and some status notes in those reports are historical.

| Finding | Correction and evidence |
| --- | --- |
| Incomplete native output reported as success | Truncation and repetition fail the job. Untimed nonempty segments fail instead of disappearing. Native timing regressions cover mixed output. |
| Model word times rewritten | Native overlaps and zero-width words are preserved. Start order and source bounds are validated. Padding is clamped before adding the exact sample offset. |
| Audio starts before the source clock | Both decoders retain PTS gaps, normalize container origins, and pad/trim to one duration. Real MP4, TS, and WebM fixtures cover shifted clocks. |
| Incompatible VOD preview codecs | Download selection prefers H.264/AAC MP4. A managed proxy conversion handles fallback media. A real local VP9/Opus fixture verifies conversion. |
| Chat or analysis starts before media | Rust rejects these jobs before starting a helper. Probe or download the media first. Chat receives the active duration and drops out-of-source messages. |
| Old or cancelled results mutate the project | Source generations fence results. Artifact commit and successful job transition share one lock. Project replacement cancels peer jobs. |
| Cancellation leaves descendants running | Helpers keep children in the worker process group. Forced cancellation reaches blocked native workers and descendants. Real process fixtures verify pipe closure and cancellation. |
| Seek overwritten by an old decoder update | Decoder clock mode holds time during buffering. Sync updates carry the seek revision. A stale update returns a conflict. |
| Hidden failed jobs and clipped transcript words | The inspector shows structured errors and active-only cancellation. Source rows retain long content and exact word/message clicks. |
| Stale search and expensive polling | Search invalidates on project revision and chat offset. Lightweight status polling avoids project-array copies. |
| Settings retry loop or busy saved port | A failed save is surfaced once per change. A saved API startup failure opens the GUI with an error. Headless settings changes persist. |
| Async batch command exits before its job | Batch jobs require `--wait`. Batch and API server flags cannot be combined. Server mode prints one discovery record. |

The source table and timeline cache also receive focused UI and invalidation tests. The source table uses an interval index to find the current word independently of chat rows. Keyed text highlights keep that word visible inside tall rows. Manual wheel input pauses follow and still scrolls the table. An independent re-check found no P1 or P2 issue in these fixes. See [performance.md](performance.md) for timeline measurements and [validation.md](validation.md) for the final checks.

## Verification limits

Local media decode, waveform jobs, project IO, HTTP lifecycle, cancellation, and native UI input have executable tests. Model adapters use controlled model responses in tests. Actual Parakeet/Cohere/YAMNet inference and live YouTube/Twitch acquisition have not been verified with production weights or live provider sources. Cross-platform packaging and runtime behavior outside Apple silicon remain separate work.

ELI5 TL;DR: Video, words, chat, and sound share one clock. We fixed cases that could move them apart, hide errors, or leave work running after cancellation. Real models and live sites still need their own checks.
