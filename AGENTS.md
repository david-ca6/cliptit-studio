# Project instructions

- Write ASCII prose. Use clear, direct sentences and active voice.
- Implement the application in Rust with anomalyco/Rune for the native UI.
- Route editor actions through the shared core command layer. Keep UI and API behavior consistent.
- Use integer milliseconds on the source timeline. Preserve model word timestamps.
- Keep the scripting API off by default. Bind only to loopback and require a per-process bearer token.
- Use argument arrays for helpers. Do not execute user input through a shell.
- Do not download model weights or upload recordings without an explicit user action.
- Mark synthetic data as demo data. Never present demo scores as model inference.
- Run formatting, relevant tests, and a native UI build before committing implementation changes.
