# Independent code review - 2026-12-10

Reviewed the working tree based on `ba19635`. Scope: native Rust ASR, shared command and job behavior, API controls, CLI lifecycle, and UI synchronization. This review did not change implementation files.

## Findings

### P2: Forced job cancellation can leave a decoder running

Location: `crates/cliptit-core/src/jobs.rs`, `terminate_helper` and the pipe reader joins in `run_helper`; `helpers/cliptit_helper.py`, `start_process`.

The Rust worker owns one process group, but Python starts its decoder and provider children in separate sessions. If Python is inside a blocking native inference call when cancellation arrives, its signal handler cannot clean up those children before the two-second deadline. The fallback kills only the Python process group. A surviving descendant can retain the job's output pipes, so the reader joins also keep the job in `running`.

Reproduced through the authenticated API with a helper fixture that imports the real Python `start_process`, starts `/bin/sleep 60`, and then calls `ctypes.CDLL(None).sleep(60)`. After `cancel_job` and 2.8 seconds, the descendant was still alive and the job status remained `running`. The fixture processes were removed after the check.

Required correction: include decoder and provider descendants in forced cancellation. Keep the job process group consistent, or track and stop all descendant groups. Cover cancellation while the helper cannot execute Python signal handlers.

Status at report creation: fix in progress.

### P2: Native ASR can report an incomplete chunk as complete

Location: `crates/cliptit-asr/src/backend.rs`, the `session.run` outcome match, originally lines 329-345.

`OutputTruncated` and `OutputRepetition` previously returned their partial transcript as `Ok`. The pipeline then advanced to the next source chunk and wrote normal completion provenance. The pinned runtime explicitly defines both results as incomplete. A stderr warning did not preserve this fact in the saved transcript.

Trigger: a native session returns either error with `partial: Some(...)`. No actual model weights were used to force this decoder outcome during review.

Status at report creation: corrected in source. Both outcomes now use the inference error path. The next focused test/build pass must validate the change.

### P2: One untimed segment can disappear from an otherwise timed native result

Location: `crates/cliptit-asr/src/timing.rs:81`, `group_words_into_segments`, originally line 226.

The timestamp check only requires one nonempty timed word in the entire chunk. The grouping code then omits any text segment that has no native words. This can turn a mixed alignment result into a successful transcript with missing text. The pinned Cohere implementation can retain segment text while omitting that piece's words after an alignment failure.

Reproduced with the current projector in a scratch Rust harness: `raw.text = "kept lost"`; segment 0 contains `kept` and one native word; segment 1 contains `lost` and zero words. `project_chunk` returned `Ok` with only the `kept` span. The full source text was not preserved.

Required correction: reject any nonempty native segment without usable native words. Do not silently omit it or invent word times.

Status at report creation: reported for correction.

### P2: The inspector omits asynchronous job errors

Location: `crates/cliptit-studio/src/ui/workspace.rs`, the inspector job loop, originally line 225.

The inspector read a nonexistent JSON `message` field from `Job`. Actual job failures use `error.message` and `diagnostics`. An asynchronous missing-model or decoder failure therefore showed only its failed status, with no cause or recovery detail.

Reproduction: start transcription with unavailable model dependencies or weights, then inspect the failed job. The API contains the error, but the original inspector rendered a blank detail line.

Status at report creation: corrected in source. The inspector now reads the structured error or bounded diagnostic text, and shows Cancel only for active jobs. Visual verification remains with the main implementation pass.

### P2: Long transcript segments hide their later words

Location: `crates/cliptit-studio/src/ui/sources.rs`, the transcript virtual row builder, originally lines 139-148.

Every transcript segment previously used a fixed 84-pixel height and clipped its contents. A native segment can contain a full chunk of speech. A long paragraph wraps beyond the row, which hides later words and prevents direct word seeking.

Reproduction: import one timed segment with about 60 words, then inspect it in the normal source panel width. The fixed height leaves too little room for the wrapped words.

Status at report creation: corrected in source. Rows now use a minimum height and can grow. The pinned Rune virtual row API retains measured heights, so the 84-pixel estimate does not impose a fixed height. A long-segment visual check is still required.

## Verification

- `cargo test -p cliptit-asr --lib`: 23 passed. This includes generated WAV decoding, exact sample chunking, mocked native inference, word timing validation, and MP4/TS source-clock checks with zero and five-second container shifts.
- `cargo test -p cliptit-core --test api`: 5 passed. This covers bearer authentication, browser Origin rejection, strict Host checks, request limits, body deadlines, and listener shutdown.
- Ran the deterministic cancellation fixture and the mixed-segment projector harness described above.
- Did not repeat the full workspace test or native UI build while other agents owned implementation and validation.

## Remaining verification limits

No actual Parakeet or Cohere weights were loaded. Model-native word timing quality, real inference device fallback, real output truncation, and cancellation inside real model inference remain unverified. Mocked inference proves the adapter contract, not model accuracy.

The projector still normalizes overlapping word times, as covered by its existing overlap test. This differs from preserving raw model values. No real supported model output with overlapping words was available in this review, so this is a contract check to resolve before claiming exact timestamp preservation for every model output.

The main pass must run formatting, relevant tests after the fixes, a native UI build, and visual checks for long transcript rows, failed job details, seek synchronization, and headless startup without a window.
