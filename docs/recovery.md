# Project safety and crash recovery

Analysis results can take a long time to produce. CliptIt Studio tracks unsaved project work in the shared core, asks before it replaces that work, and keeps versioned recovery snapshots so that a crash or forced quit does not lose finished results.

## Saved state

The core records the project revision that matches the saved or loaded file. `get_status` and `get_state` report `dirty: true` when the project has changes that `save_project` has not written.

- `load_project`, `new_project`, and `load_demo` start a clean project.
- Marker edits, `import_project`, `import_media`, imported artifacts, and finished helper jobs make the project dirty.
- `save_project` marks the saved revision clean. Edits made while the file is written keep the project dirty.
- Transport, viewport, selection, search, and settings commands do not change the saved state.

## Replacement policy

These commands replace the open project: `new_project`, `load_demo`, `load_project`, `import_project`, `import_media`, `recover_project`, a media `import_artifact`, and `start_job` with `probe_media` or `download_vod`. When the project is dirty or a job is running, the core refuses them with HTTP 409 and this error:

```json
{"code":"conflict","message":"The project has unsaved changes. Save it, or retry with discard_unsaved: true.","details":{"reason":"unsaved_work","unsaved_changes":true,"active_jobs":0}}
```

The core never prompts. A script either saves first or repeats the command with `"discard_unsaved": true`. For a media job, set the flag in the request: `{"command":"start_job","request":{"operation":"probe_media","input_path":"/media.mp4","discard_unsaved":true}}`. The helper does not receive this flag. A media job also refuses to apply its result when the project became dirty with new edits after the job started. That job ends as `stale`.

## Native window

The native UI uses the same core errors. A refused replacement opens a confirmation with **Save**, **Discard and continue**, and **Cancel**. The window registers Rune's `App::on_close_request` for the close button, Alt+F4, and Cmd+W, and `App::on_quit_request_with_reason` for Cmd+Q and Dock Quit. With unsaved work or running jobs, the hook returns `Defer` and shows **Save and quit**, **Quit without saving**, and **Cancel**. An approved choice calls `Tx::quit`, which does not ask again. A logout, restart, or shutdown is not blocked: the session keeps its recovery snapshot instead. `App::on_quit` writes or discards the snapshot on every quit path. The top bar shows **UNSAVED** while the project is dirty.

## Recovery snapshots

Each session that enables recovery writes one snapshot file, `<session>.recovery.json`, in the recovery directory. It also holds an exclusive OS lock on `<session>.lock` for its lifetime. A snapshot is version 1 JSON with the full project, the original saved project path, the source ID, and every finished helper artifact (job ID, operation, source ID, and artifact path). Model word timestamps and all other integer source times are stored unchanged.

A background writer replaces the snapshot atomically: it writes a temporary file, synchronizes it, renames it, and synchronizes the directory on Unix. If the directory sync fails, the new file is already in place but is not confirmed: the write reports an error, `written_revision` does not change, and a later write replaces the file or a clean project removes it. A file system that reports that it cannot synchronize a directory (`EINVAL`, `ENOTSUP`, or `EOPNOTSUPP`) is accepted. On Windows the rename is the durability point. The complete snapshot file, with its header and final newline, must fit in the 256 MiB project limit that readers enforce. A larger snapshot fails before the rename, and the previous snapshot stays readable. Writes follow project changes and save-path changes. A burst of ordinary edits is coalesced: the writer waits for 400 ms without changes, and at most 2 s. Helper results checkpoint before the job can report success. If that checkpoint fails, the job reports failure and the editor retains the imported result with an instruction to save it. A clean project removes the snapshot. Write and removal failures appear in `recovery.error` in status, in the native status bar, and as the `checkpoint_recovery` error. The next successful write clears the error.

The native application and headless mode enable recovery in `recovery/` beside the settings file. Set `CLIPTIT_RECOVERY_DIR` to choose another directory. Library engines and tests keep recovery off unless they call `Engine::enable_recovery`.

| Command | Result |
| --- | --- |
| `list_recovery` | This session's recovery status and snapshots from other sessions, newest first. `owner_active` is true while another process holds the lock. Unreadable snapshots are listed with `error`. |
| `recover_project` | Opens a snapshot as an unsaved project, keeps its original `project_path` for a later explicit save, and removes the old snapshot after this session confirms its own copy of the recovered project. Edits made during recovery are kept in that copy. If another command replaces the project first, or the checkpoint fails, the old snapshot stays and `error` says why. Refused while the owner runs. |
| `discard_recovery` | Deletes a snapshot that no running session owns. |
| `checkpoint_recovery` | Writes or removes this session's snapshot now. |

Recovery never writes the user's project file. Only `save_project` writes it. At startup, the native UI offers **Recover**, **Discard**, or **Later** for snapshots whose owner is gone. Headless mode prints the count to stderr. At exit, a dirty session prints the path of the snapshot it kept.

## Limits

- A crash within about 2 s of an ordinary edit can lose that edit. A helper job reports success only after its imported result and source identity are durable. Artifact files in the jobs directory remain.
- Each write serializes the whole project, up to the 256 MiB project limit. Very large projects write more data per change.
- Recovered artifact paths point into the jobs directory. Deleting that directory does not affect the recovered project, but it removes the source artifacts.
- A session creates its lock file before it locks it, so listing never deletes a lock file. A session that crashes with a clean project leaves an empty lock file. It is harmless and is not listed.
- Owner detection uses OS file locks. A network file system without lock support can report a stale owner state.
- Media paths are not copied. A recovered project needs the original media file to play.
- A job that was running at crash time is not resumed. Start it again after recovery.

ELI5 TL;DR: The app knows when you have work that is not saved. It asks before it throws that work away, and scripts must say "discard" on purpose. While you work, it keeps a safety copy. If the app crashes, the next start offers that copy back. Your real project file only changes when you save.
