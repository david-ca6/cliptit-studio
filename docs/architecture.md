# Architecture

## Boundaries

`cliptit-core` owns serializable project data, validation, the editor command engine, search, analytics, settings, and the loopback API. It must build and test without Rune or a display server.

`cliptit-studio` owns process startup, CLI handling, and the Rune native UI. Its controls dispatch core commands. The UI may cache render data, but it must not keep a second editable playhead or project.

`helpers` contains optional process adapters for upstream download and inference tools. Helpers exchange versioned JSON, write diagnostics to stderr, and preserve upstream failure details. Rust owns job lifecycle and project mutation. Helpers never control the UI directly.

## Shared time

All source times use unsigned integer milliseconds. A media source starts at zero. Provider offsets are normalized on import. Chat delay is stored separately and applied consistently to graphs, search results, and displayed chat. Transcript spans preserve original word boundaries and timing precision.

Use half-open ranges `[start_ms, end_ms)`. Validate finite confidence values, monotonic word intervals, source duration, unique IDs, and file format version on load. Reject malformed imports without changing the active project.

## Commands and state

The UI and HTTP API both call `Engine::execute(Command)`. The engine serializes mutations under a shared lock and exposes `Engine::snapshot()`. Search is read-only. Long work runs outside the state lock and returns job IDs. Results apply in one validated mutation, fenced to the source/project that started the job.

State snapshots contain the project, transport, timeline viewport, selection, markers, and job status. The project format is versioned JSON for the first milestone. Large derived arrays can move into a cache directory without changing the project time contract.

## External programs

Call programs with `std::process::Command` argument arrays. Do not interpolate URLs or file paths into shell commands. Capture exit status and bounded diagnostics. Source URLs must use supported YouTube/Twitch hosts. Use application-owned output directories and temporary files, then rename successful artifacts.

Model weights remain external artifacts. Record model ID, revision, inference runtime, language, timestamp granularity, and generation parameters with each transcript. First-run model downloads must follow an explicit user command.

## Review gates

Test time validation, chat bucket boundaries, unique-author engagement, search seeking, invalid project rollback, API authentication, API opt-in, command discovery, and headless startup. Build the native Rune app. Inspect its rendered output and element tree with Rune's own headless tooling. Review each implementation increment with the requested Codex and Neon agents.
