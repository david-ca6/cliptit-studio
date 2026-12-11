# CliptIt Studio

CliptIt Studio helps VTuber clippers find useful moments in long recordings. It combines the video, chat, transcript, and audio evidence on one source timeline.

## Workspace

The workspace uses a dense NLE layout. A searchable source table sits on the left with columns in this order: timestamp, transcript, chat. Transcript and chat appear side by side on one source clock. The video viewer sits above the timeline in the center. The Moments panel on the right collects clips and bookmarks. A bottom timeline shows the waveform, audio event bands, chat activity, and chat engagement.

The playhead is the single source of time. Seeking from a transcript word, chat message, graph, keyboard shortcut, or script updates the viewer and source table. Follow mode keeps the current transcript and nearby chat visible. Manual scrolling pauses follow mode until the user resumes it. Presentation rows can group nearby source events, but word and chat clicks retain their exact millisecond times.

Use a dark graphite surface, clear type, thin separators, cyan transport and waveform accents, and amber highlights for promising moments. Class colors must have text labels. The timeline is a work surface, not a dashboard of cards.

## Feature definitions

1. Import a local recording or acquire a YouTube/Twitch VOD with yt-dlp.
2. Acquire available replay chat with a Python helper. Preserve source IDs, authors, message text, and source-relative timestamps. Explain when replay chat is absent or unavailable.
3. Activity means message count per time bucket. Engagement means unique authors per bucket. Expose both raw counts; do not invent an opaque engagement score. Keep chat delay as an explicit user-adjustable offset.
4. Generate min/max waveform peaks and RMS audio energy from decoded audio. Store multiple resolutions for long recordings.
5. Run YAMNet on 16 kHz mono audio. Draw class-colored bands behind the waveform, with confidence available for inspection. Keep overlapping events and an unknown state. A class is model evidence, not a judgment that a moment is good.
6. Transcribe with Parakeet v3, Cohere Transcribe 2, or Transcribe 2 Nano. Keep word or subword start/end times from the model. Never distribute segment time evenly across words and label it word timing.
7. Search chat and transcript together or separately. Return source, exact text, and seek time. Search must remain usable on multi-hour recordings.
8. Mark source ranges and open each clip in its own three-track editor. Split, delete, move and reorder linked video and audio segments. Adjust track and segment volume, center zoom, and keyframes. Save edits with the project. Final clip rendering is a later milestone.
9. Generate subtitles from the dialogue track. Group words into phrases, adjust cue timing and text, and preview the clip with a shared font, fill, two outlines and a shadow. Keep original transcript timings separate from estimated subtitle timings.

## Agent control

Every editor action has a typed core command and an API equivalent. Commands cover project IO, source import, jobs, seek, play/pause, rate, timeline zoom, search, selection, markers, and settings. Expose command discovery and state snapshots. Return structured errors and stable IDs.

The API is off by default. Settings can enable it for future starts. The top bar can enable it for this process only. `--scripting-api` starts it for the current process and prints a single JSON discovery record with the port, URL, and token to stdout. Send logs to stderr. `--headless` runs without a window; it requires API activation or an explicit batch command. GUI mode must not be a dependency of the headless command engine.

Use a random port on 127.0.0.1 unless the user selects a port. Generate a fresh cryptographic token for each process. Require bearer authentication. Reject browser origins, avoid permissive CORS, bound request sizes, and avoid exposing the token in project files or logs.

## Delivery sequence

- Foundation: tested Rust command engine, project format, authenticated API, headless CLI, Rune NLE workspace, searchable timed demo, project loading, and synchronized seeking.
- Ingest: cancellable YouTube/Twitch jobs, chat normalization, local media probe, waveform generation, visible errors and progress.
- Models: local model provisioning and verified Parakeet/Cohere word timing, YAMNet inference and class bands.
- Scale: paged search, waveform pyramids, virtualized source lists, resumable jobs, large-VOD profiling, and platform packaging.

Each milestone must identify working features and pending integrations. A polished demo is useful only when its synthetic data is clearly labeled.
