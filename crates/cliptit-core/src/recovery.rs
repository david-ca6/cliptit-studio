//! Versioned crash-recovery snapshots for unsaved project work.
//!
//! Each engine session that enables recovery owns one locked lock file and at
//! most one snapshot in the recovery directory. A background writer replaces
//! the snapshot atomically after meaningful project changes. Transport, view,
//! and settings changes never write a snapshot. The user's project file is
//! never written here: only `save_project` writes it.

use crate::{
    CoreError, Engine, ErrorCode, HelperOperation, MAX_PROJECT_BYTES, Project,
    engine::State,
    model::random_id,
    persistence::{AtomicWriteError, atomic_json_bounded},
};
use serde::{Deserialize, Serialize, de::IgnoredAny};
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{BufReader, Read},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const RECOVERY_FORMAT_VERSION: u32 = 1;
const RECOVERY_KIND: &str = "cliptit_recovery";
const SNAPSHOT_SUFFIX: &str = ".recovery.json";
const LOCK_SUFFIX: &str = ".lock";
/// Coalesce bursts of edits. A steady stream still writes at least this often.
const QUIET_PERIOD: Duration = Duration::from_millis(400);
const MAX_WRITE_DELAY: Duration = Duration::from_secs(2);

/// Recovery state reported in snapshots and status responses.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct RecoveryStatus {
    pub enabled: bool,
    #[serde(default)]
    pub session_id: Option<String>,
    /// The snapshot for this session. It exists only while `written_revision` is set.
    #[serde(default)]
    pub path: Option<String>,
    /// The project revision held by the snapshot on disk, if any.
    #[serde(default)]
    pub written_revision: Option<u64>,
    #[serde(default)]
    pub write_count: u64,
    /// The last write or removal error. A later successful write clears it.
    #[serde(default)]
    pub error: Option<String>,
}

/// A finished helper result that was merged into the recovered project.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct RecoveredArtifact {
    pub job_id: String,
    pub operation: HelperOperation,
    pub source_id: String,
    pub artifact_path: String,
    #[serde(default)]
    pub finished_at_ms: Option<u64>,
}

/// A snapshot that another session left behind.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct RecoveryEntry {
    pub session_id: String,
    pub path: String,
    /// True while the owning process still holds its session lock.
    pub owner_active: bool,
    #[serde(default)]
    pub written_at_ms: u64,
    #[serde(default)]
    pub project_revision: u64,
    #[serde(default)]
    pub project_path: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub source_id: String,
    #[serde(default)]
    pub is_demo: bool,
    #[serde(default)]
    pub artifacts: Vec<RecoveredArtifact>,
    /// Set when the snapshot cannot be read. It can still be discarded.
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Serialize)]
struct SnapshotRef<'a> {
    format_version: u32,
    kind: &'static str,
    session_id: &'a str,
    pid: u32,
    written_at_ms: u64,
    project_revision: u64,
    project_path: Option<&'a str>,
    title: &'a str,
    source_id: &'a str,
    is_demo: bool,
    artifacts: &'a [RecoveredArtifact],
    project: &'a Project,
}

#[derive(Deserialize)]
struct SnapshotHeader {
    format_version: u32,
    kind: String,
    #[serde(default)]
    written_at_ms: u64,
    #[serde(default)]
    project_revision: u64,
    #[serde(default)]
    project_path: Option<String>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    source_id: String,
    #[serde(default)]
    is_demo: bool,
    #[serde(default)]
    artifacts: Vec<RecoveredArtifact>,
    #[serde(default, rename = "project")]
    _project: IgnoredAny,
}

#[derive(Deserialize)]
struct SnapshotFile {
    format_version: u32,
    kind: String,
    #[serde(default)]
    project_path: Option<String>,
    #[serde(default)]
    artifacts: Vec<RecoveredArtifact>,
    project: Project,
}

pub(crate) struct Recovery {
    dir: PathBuf,
    session_id: String,
    snapshot_path: PathBuf,
    lock_path: PathBuf,
    _lock: File,
    written_revision: Option<u64>,
    /// The project generation held by the snapshot on disk, if any.
    written_generation: Option<u64>,
    written_project_path: Option<String>,
    written_artifact_count: usize,
    /// The user discarded this revision. Do not write it again.
    skip_revision: Option<u64>,
    write_count: u64,
    error: Option<String>,
    /// A renamed snapshot whose directory sync failed may be on disk. It is
    /// not confirmed, so it never counts as written, but cleanup removes it.
    unconfirmed: bool,
    /// The largest snapshot file to write. Readers refuse larger files.
    byte_limit: u64,
    /// Artifact records restored from an earlier session's snapshot.
    pub(crate) carried_artifacts: Vec<RecoveredArtifact>,
    notify: Sender<()>,
    write_gate: Arc<Mutex<()>>,
}

impl Recovery {
    pub(crate) fn notify(&self) {
        let _ = self.notify.send(());
    }

    pub(crate) fn status(&self) -> RecoveryStatus {
        RecoveryStatus {
            enabled: true,
            session_id: Some(self.session_id.clone()),
            path: Some(self.snapshot_path.to_string_lossy().into_owned()),
            written_revision: self.written_revision,
            write_count: self.write_count,
            error: self.error.clone(),
        }
    }
}

impl Drop for Recovery {
    fn drop(&mut self) {
        // Keep the lock file beside a snapshot so a later session can find it.
        if self.written_revision.is_none() && !self.unconfirmed {
            let _ = fs::remove_file(&self.lock_path);
        }
    }
}

enum Plan {
    Nothing,
    Remove(PathBuf),
    Write {
        path: PathBuf,
        session_id: String,
        revision: u64,
        generation: u64,
        limit: u64,
        project: Box<Project>,
        project_path: Option<String>,
        artifacts: Vec<RecoveredArtifact>,
    },
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

fn valid_session_id(session_id: &str) -> Result<(), CoreError> {
    if session_id.len() == 32
        && session_id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        Ok(())
    } else {
        Err(CoreError::validation(
            "session_id must be a 32-character lowercase hex recovery session ID",
        ))
    }
}

/// True while another live engine holds the session lock.
fn owner_active(lock_path: &Path) -> bool {
    let Ok(file) = OpenOptions::new().read(true).write(true).open(lock_path) else {
        return false;
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(TryLockError::WouldBlock) => true,
        Err(TryLockError::Error(_)) => false,
    }
}

fn read_limited<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, CoreError> {
    let file = File::open(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            CoreError::new(
                ErrorCode::NotFound,
                format!("Recovery snapshot not found: {}", path.display()),
            )
        } else {
            error.into()
        }
    })?;
    if file.metadata()?.len() > MAX_PROJECT_BYTES {
        return Err(CoreError::new(
            ErrorCode::RequestTooLarge,
            format!("Recovery snapshot exceeds {MAX_PROJECT_BYTES} bytes"),
        ));
    }
    Ok(serde_json::from_reader(BufReader::new(
        file.take(MAX_PROJECT_BYTES),
    ))?)
}

fn check_version(format_version: u32, kind: &str) -> Result<(), CoreError> {
    if format_version != RECOVERY_FORMAT_VERSION || kind != RECOVERY_KIND {
        return Err(CoreError::new(
            ErrorCode::UnsupportedVersion,
            "Unsupported recovery snapshot version",
        ));
    }
    Ok(())
}

fn writer(state: Weak<Mutex<State>>, notifications: Receiver<()>) {
    while notifications.recv().is_ok() {
        let first = Instant::now();
        loop {
            let remaining = MAX_WRITE_DELAY.saturating_sub(first.elapsed());
            if remaining.is_zero() {
                break;
            }
            match notifications.recv_timeout(QUIET_PERIOD.min(remaining)) {
                Ok(()) => continue,
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
        let Some(inner) = state.upgrade() else {
            return;
        };
        // Failures are kept in RecoveryStatus for the UI and API.
        let _ = Engine { inner }.flush_recovery();
    }
}

impl Engine {
    /// Enable crash recovery snapshots in `dir` for this engine session.
    /// Hosts call this once at startup. Library and test engines keep it off.
    pub fn enable_recovery(&self, dir: impl Into<PathBuf>) -> Result<RecoveryStatus, CoreError> {
        let dir = std::path::absolute(dir.into())?;
        fs::create_dir_all(&dir)?;
        let session_id = random_id()?;
        let lock_path = dir.join(format!("{session_id}{LOCK_SUFFIX}"));
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&lock_path)?;
        // The file is new, so only an observer's brief probe can hold it.
        // Wait for that probe instead of failing the session.
        if let Err(error) = lock.lock() {
            let _ = fs::remove_file(&lock_path);
            return Err(CoreError::new(
                ErrorCode::Io,
                format!("Cannot lock the recovery session: {error}"),
            ));
        }
        let (notify, notifications) = mpsc::channel();
        let weak = Arc::downgrade(&self.inner);
        thread::Builder::new()
            .name("cliptit-recovery".into())
            .spawn(move || writer(weak, notifications))?;
        let mut state = self.lock();
        if state.recovery.is_some() {
            drop(state);
            let _ = fs::remove_file(&lock_path);
            return Err(CoreError::new(
                ErrorCode::Conflict,
                "Recovery is already enabled for this engine",
            ));
        }
        let recovery = Recovery {
            snapshot_path: dir.join(format!("{session_id}{SNAPSHOT_SUFFIX}")),
            dir,
            session_id,
            lock_path,
            _lock: lock,
            written_revision: None,
            written_generation: None,
            written_project_path: None,
            written_artifact_count: 0,
            skip_revision: None,
            write_count: 0,
            error: None,
            unconfirmed: false,
            byte_limit: MAX_PROJECT_BYTES,
            carried_artifacts: Vec::new(),
            notify,
            write_gate: Arc::new(Mutex::new(())),
        };
        if state.dirty() {
            recovery.notify();
        }
        let status = recovery.status();
        state.recovery = Some(recovery);
        Ok(status)
    }

    /// Write or remove this session's snapshot now. Unsaved work is written;
    /// a clean project removes the snapshot. Errors are also kept in status.
    pub fn flush_recovery(&self) -> Result<RecoveryStatus, CoreError> {
        let gate = match &self.lock().recovery {
            Some(recovery) => recovery.write_gate.clone(),
            None => return Ok(RecoveryStatus::default()),
        };
        let _serial = gate.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let plan = {
            let state = self.lock();
            let Some(recovery) = &state.recovery else {
                return Ok(RecoveryStatus::default());
            };
            let revision = state.project_revision;
            let wanted = state.dirty() && recovery.skip_revision != Some(revision);
            if !wanted {
                if recovery.written_revision.is_some() || recovery.unconfirmed {
                    Plan::Remove(recovery.snapshot_path.clone())
                } else {
                    Plan::Nothing
                }
            } else if !recovery.unconfirmed
                && recovery.written_revision == Some(revision)
                && recovery.written_generation == Some(state.generation)
                && recovery.written_project_path.as_deref() == state.project_path()
                && recovery.written_artifact_count == recovery.carried_artifacts.len()
            {
                Plan::Nothing
            } else {
                // Completion stages these records before checkpointing.
                // Session job history can include other projects and must
                // not change this project's snapshot or freshness count.
                let artifacts = recovery.carried_artifacts.clone();
                Plan::Write {
                    path: recovery.snapshot_path.clone(),
                    session_id: recovery.session_id.clone(),
                    revision,
                    generation: state.generation,
                    limit: recovery.byte_limit,
                    project: Box::new(state.project.clone()),
                    project_path: state.project_path().map(str::to_owned),
                    artifacts,
                }
            }
        };
        // File IO runs without the state lock.
        let outcome = match plan {
            Plan::Nothing => return Ok(self.recovery_status()),
            Plan::Remove(path) => match fs::remove_file(&path) {
                Ok(()) => Ok(None),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(AtomicWriteError {
                    error: error.into(),
                    replaced: false,
                }),
            },
            Plan::Write {
                path,
                session_id,
                revision,
                generation,
                limit,
                project,
                project_path,
                artifacts,
            } => atomic_json_bounded(
                &path,
                &SnapshotRef {
                    format_version: RECOVERY_FORMAT_VERSION,
                    kind: RECOVERY_KIND,
                    session_id: &session_id,
                    pid: std::process::id(),
                    written_at_ms: now_ms(),
                    project_revision: revision,
                    project_path: project_path.as_deref(),
                    title: &project.title,
                    source_id: &project.id,
                    is_demo: project.is_demo,
                    artifacts: &artifacts,
                    project: &project,
                },
                limit,
            )
            .map(|()| Some((revision, generation, project_path, artifacts.len()))),
        };
        let mut state = self.lock();
        state.revision = state.revision.wrapping_add(1);
        let recovery = state
            .recovery
            .as_mut()
            .expect("Recovery stays enabled once set");
        match outcome {
            Ok(written) => {
                recovery.written_revision = written.as_ref().map(|(revision, ..)| *revision);
                recovery.written_generation =
                    written.as_ref().map(|(_, generation, ..)| *generation);
                recovery.written_artifact_count = written.as_ref().map_or(0, |(.., count)| *count);
                recovery.written_project_path = written.and_then(|(_, _, path, _)| path);
                recovery.write_count = recovery.write_count.wrapping_add(1);
                recovery.unconfirmed = false;
                recovery.error = None;
                Ok(recovery.status())
            }
            Err(AtomicWriteError { error, replaced }) => {
                // The written_* fields still describe the last confirmed
                // snapshot. A replaced but unsynced file is only cleaned up.
                recovery.unconfirmed |= replaced;
                let message = format!("Recovery snapshot was not updated: {error}");
                recovery.error = Some(message.clone());
                Err(CoreError::new(error.code, message))
            }
        }
    }

    /// Flush at process exit. A clean session also removes its lock file;
    /// unsaved work keeps both files for the next session.
    pub fn finish_recovery(&self) -> Result<RecoveryStatus, CoreError> {
        let status = self.flush_recovery()?;
        if status.enabled && status.written_revision.is_none() {
            let state = self.lock();
            if let Some(recovery) = &state.recovery
                && recovery.written_revision.is_none()
                && !recovery.unconfirmed
            {
                let _ = fs::remove_file(&recovery.lock_path);
            }
        }
        Ok(status)
    }

    /// Remove this session's snapshot and stop writing the current revision.
    /// Use after the user explicitly discards unsaved work, such as on quit.
    pub fn discard_session_recovery(&self) -> Result<RecoveryStatus, CoreError> {
        {
            let mut state = self.lock();
            let revision = state.project_revision;
            match state.recovery.as_mut() {
                Some(recovery) => recovery.skip_revision = Some(revision),
                None => return Ok(RecoveryStatus::default()),
            }
        }
        self.flush_recovery()
    }

    pub fn recovery_status(&self) -> RecoveryStatus {
        self.lock()
            .recovery
            .as_ref()
            .map(Recovery::status)
            .unwrap_or_default()
    }

    fn recovery_dir(&self) -> Result<(PathBuf, String), CoreError> {
        self.lock()
            .recovery
            .as_ref()
            .map(|recovery| (recovery.dir.clone(), recovery.session_id.clone()))
            .ok_or_else(|| {
                CoreError::new(
                    ErrorCode::Unsupported,
                    "Crash recovery is not enabled for this session",
                )
            })
    }

    /// List snapshots from other sessions, newest first. Empty when recovery is off.
    pub fn recovery_entries(&self) -> Result<Vec<RecoveryEntry>, CoreError> {
        let Ok((dir, own)) = self.recovery_dir() else {
            return Ok(Vec::new());
        };
        let mut entries = Vec::new();
        for item in fs::read_dir(&dir)? {
            let item = item?;
            let name = item.file_name().to_string_lossy().into_owned();
            // Lock files without a snapshot are left alone. A starting session
            // creates its lock file before it can lock it, so an unlocked lock
            // file can belong to a live owner. Removing it would detach that
            // owner's lock from the path that other sessions check.
            let Some(session_id) = name.strip_suffix(SNAPSHOT_SUFFIX) else {
                continue;
            };
            if session_id == own || valid_session_id(session_id).is_err() {
                continue;
            }
            let path = item.path();
            let owner_active = owner_active(&dir.join(format!("{session_id}{LOCK_SUFFIX}")));
            let mut entry = RecoveryEntry {
                session_id: session_id.into(),
                path: path.to_string_lossy().into_owned(),
                owner_active,
                written_at_ms: 0,
                project_revision: 0,
                project_path: None,
                title: String::new(),
                source_id: String::new(),
                is_demo: false,
                artifacts: Vec::new(),
                error: None,
            };
            match read_limited::<SnapshotHeader>(&path).and_then(|header| {
                check_version(header.format_version, &header.kind)?;
                Ok(header)
            }) {
                Ok(header) => {
                    entry.written_at_ms = header.written_at_ms;
                    entry.project_revision = header.project_revision;
                    entry.project_path = header.project_path;
                    entry.title = header.title;
                    entry.source_id = header.source_id;
                    entry.is_demo = header.is_demo;
                    entry.artifacts = header.artifacts;
                }
                Err(error) => entry.error = Some(error.message),
            }
            entries.push(entry);
        }
        entries.sort_by(|left, right| {
            right
                .written_at_ms
                .cmp(&left.written_at_ms)
                .then_with(|| left.session_id.cmp(&right.session_id))
        });
        Ok(entries)
    }

    fn orphan_paths(&self, session_id: &str) -> Result<(PathBuf, PathBuf), CoreError> {
        valid_session_id(session_id)?;
        let (dir, own) = self.recovery_dir()?;
        if session_id == own {
            return Err(CoreError::new(
                ErrorCode::Conflict,
                "This is the active session's own recovery snapshot",
            ));
        }
        let lock_path = dir.join(format!("{session_id}{LOCK_SUFFIX}"));
        if owner_active(&lock_path) {
            return Err(CoreError::new(
                ErrorCode::Conflict,
                "Another running CliptIt session still owns this recovery snapshot",
            ));
        }
        Ok((
            dir.join(format!("{session_id}{SNAPSHOT_SUFFIX}")),
            lock_path,
        ))
    }

    /// Replace the project with another session's snapshot. The recovered
    /// project stays unsaved. Its original project path is kept for a later
    /// explicit save; that file is not written here.
    pub(crate) fn recover_project(
        &self,
        session_id: &str,
        discard_unsaved: bool,
    ) -> Result<Value, CoreError> {
        let (path, lock_path) = self.orphan_paths(session_id)?;
        let file: SnapshotFile = read_limited(&path)?;
        check_version(file.format_version, &file.kind)?;
        file.project.validate()?;
        let recovered = {
            let mut state = self.lock();
            state.unsaved_work_guard(discard_unsaved)?;
            state.replace_project(file.project, file.project_path);
            state.saved_revision = None;
            if let Some(recovery) = state.recovery.as_mut() {
                recovery.carried_artifacts = file.artifacts;
                recovery.notify();
            }
            (state.generation, state.project_revision)
        };
        #[cfg(test)]
        tests::hook(tests::Stage::Imported);
        let flushed = self.flush_recovery();
        #[cfg(test)]
        tests::hook(tests::Stage::Checkpointed);
        // Remove the old snapshot only after this session holds its own copy.
        let (orphan_removed, error) = match flushed {
            Ok(_) => self.retire_orphan(&path, &lock_path, recovered),
            Err(error) => (false, Some(error.message)),
        };
        Ok(json!({
            "session_id": session_id,
            "orphan_removed": orphan_removed,
            "error": error,
            "status": self.status(),
        }))
    }

    /// Remove a recovered snapshot when this session's confirmed snapshot
    /// holds the same recovered project. `recovered` is the generation and
    /// revision that the import created. Later edits to that project keep the
    /// generation and raise the revision, so they still hold the recovered
    /// work. A replacement changes the generation, so the orphan stays.
    fn retire_orphan(
        &self,
        path: &Path,
        lock_path: &Path,
        (generation, revision): (u64, u64),
    ) -> (bool, Option<String>) {
        let Some(gate) = self
            .lock()
            .recovery
            .as_ref()
            .map(|recovery| recovery.write_gate.clone())
        else {
            return (false, None);
        };
        // Same order as flush_recovery: the gate, then the state lock. Both
        // stay held for the two unlinks, so no snapshot write or project
        // replacement can run between this check and the removal.
        let _serial = gate.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let state = self.lock();
        let confirmed = state.generation == generation
            && state.recovery.as_ref().is_some_and(|recovery| {
                !recovery.unconfirmed
                    && recovery.written_generation == Some(generation)
                    && recovery
                        .written_revision
                        .is_some_and(|written| written >= revision)
            });
        if !confirmed {
            return (
                false,
                Some(
                    "The project changed before this session confirmed its recovery snapshot. The original snapshot was kept."
                        .into(),
                ),
            );
        }
        let result = match fs::remove_file(path) {
            Ok(()) => (true, None),
            Err(error) => (false, Some(error.to_string())),
        };
        if result.0 {
            let _ = fs::remove_file(lock_path);
        }
        drop(state);
        result
    }

    /// Delete a snapshot that no running session owns.
    pub(crate) fn discard_recovery(&self, session_id: &str) -> Result<Value, CoreError> {
        let (path, lock_path) = self.orphan_paths(session_id)?;
        fs::remove_file(&path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                CoreError::new(
                    ErrorCode::NotFound,
                    format!("Recovery snapshot not found: {session_id}"),
                )
            } else {
                error.into()
            }
        })?;
        let _ = fs::remove_file(lock_path);
        Ok(json!({"session_id":session_id,"discarded":true}))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::persistence::fail_directory_sync;
    use std::{
        cell::RefCell,
        sync::atomic::{AtomicU64, Ordering},
    };

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub(crate) enum Stage {
        /// recover_project replaced the project and released the state lock.
        Imported,
        /// recover_project finished its checkpoint and has not verified it.
        Checkpointed,
    }

    type Hook = Box<dyn FnMut(Stage)>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    /// Run the test hook for `stage` on this thread, if one is set.
    pub(crate) fn hook(stage: Stage) {
        HOOK.with_borrow_mut(|hook| {
            if let Some(hook) = hook {
                hook(stage);
            }
        });
    }

    fn on_stage(wanted: Stage, mut action: impl FnMut() + 'static) {
        HOOK.set(Some(Box::new(move |stage| {
            if stage == wanted {
                action();
            }
        })));
    }

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "cliptit-recovery-unit-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn recovery(&self) -> PathBuf {
            self.0.join("recovery")
        }
        fn temporary_files(&self) -> Vec<String> {
            fs::read_dir(self.recovery())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with('.'))
                .collect()
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            HOOK.set(None);
            fail_directory_sync(false);
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn project(id: &str) -> Project {
        Project {
            id: id.into(),
            title: format!("Project {id}"),
            duration_ms: 10_000,
            ..Project::default()
        }
    }

    /// An engine with recovery on and no background writer, so each test
    /// decides exactly when a checkpoint runs.
    fn engine(scratch: &Scratch) -> Engine {
        let engine = Engine::new(project("source-a"));
        engine.enable_recovery(scratch.recovery()).unwrap();
        // Dropping the writer's only sender stops the writer thread.
        engine.lock().recovery.as_mut().unwrap().notify = mpsc::channel().0;
        engine
    }

    fn add_marker(engine: &Engine, start_ms: u64, label: &str) {
        engine
            .execute_json(json!({"command":"add_marker","start_ms":start_ms,"end_ms":start_ms + 500,"label":label}))
            .unwrap();
    }

    fn replace(engine: &Engine, id: &str) {
        engine
            .execute_json(
                json!({"command":"import_project","project":project(id),"discard_unsaved":true}),
            )
            .unwrap();
    }

    fn own_snapshot(engine: &Engine) -> PathBuf {
        PathBuf::from(engine.recovery_status().path.unwrap())
    }

    /// Leave a confirmed snapshot from a session that then ends without cleanup.
    fn orphan(scratch: &Scratch) -> (String, PathBuf) {
        let crashed = engine(scratch);
        add_marker(&crashed, 1_000, "Recovered");
        crashed.flush_recovery().unwrap();
        let session_id = crashed.recovery_status().session_id.unwrap();
        let path = own_snapshot(&crashed);
        drop(crashed);
        (session_id, path)
    }

    fn recover(engine: &Engine, session_id: &str) -> Value {
        engine
            .execute_json(json!({"command":"recover_project","session_id":session_id}))
            .unwrap()
    }

    #[test]
    fn snapshot_size_limit_covers_the_complete_envelope() {
        let scratch = Scratch::new();
        let engine = engine(&scratch);
        add_marker(&engine, 1_000, "First");
        engine.flush_recovery().unwrap();
        let path = own_snapshot(&engine);
        let size = fs::metadata(&path).unwrap().len();
        let first = engine.recovery_status().written_revision;

        // The same state at exactly the limit is written.
        {
            let mut state = engine.lock();
            let recovery = state.recovery.as_mut().unwrap();
            recovery.written_revision = None;
            recovery.byte_limit = size;
        }
        assert_eq!(engine.flush_recovery().unwrap().written_revision, first);
        assert_eq!(fs::metadata(&path).unwrap().len(), size);
        let before = fs::read(&path).unwrap();

        // The project alone fits, with its newline. The snapshot metadata
        // (header fields, duplicated title, artifacts) makes it too large.
        add_marker(&engine, 3_000, "Second");
        let project_bytes = serde_json::to_vec(&engine.snapshot().project)
            .unwrap()
            .len() as u64;
        engine.lock().recovery.as_mut().unwrap().byte_limit = project_bytes + 1;
        let error = engine.flush_recovery().unwrap_err();
        assert_eq!(error.code, ErrorCode::RequestTooLarge);
        assert!(
            error
                .message
                .starts_with("Recovery snapshot was not updated")
        );
        let status = engine.recovery_status();
        assert_eq!(status.written_revision, first);
        assert!(status.error.is_some());
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(scratch.temporary_files().is_empty());
        // The kept snapshot is still readable.
        read_limited::<SnapshotFile>(&path).unwrap();

        // A larger limit writes the new revision and clears the error.
        engine.lock().recovery.as_mut().unwrap().byte_limit = MAX_PROJECT_BYTES;
        let status = engine.flush_recovery().unwrap();
        assert_eq!(
            status.written_revision,
            Some(engine.status().project_revision)
        );
        assert!(status.error.is_none());
    }

    #[test]
    fn directory_sync_failure_never_confirms_a_snapshot() {
        let scratch = Scratch::new();
        let engine = engine(&scratch);
        let path = own_snapshot(&engine);
        add_marker(&engine, 1_000, "First");
        fail_directory_sync(true);
        let error = engine.flush_recovery().unwrap_err();
        fail_directory_sync(false);
        assert!(error.message.contains("was replaced"));
        let status = engine.recovery_status();
        assert_eq!(status.written_revision, None);
        assert!(status.error.is_some());
        assert!(path.exists());

        // A retry confirms the same revision.
        let status = engine.flush_recovery().unwrap();
        let first = status.written_revision;
        assert_eq!(first, Some(engine.status().project_revision));
        assert!(status.error.is_none());

        add_marker(&engine, 3_000, "Second");
        fail_directory_sync(true);
        engine.flush_recovery().unwrap_err();
        fail_directory_sync(false);
        assert_eq!(engine.recovery_status().written_revision, first);

        // A save makes the project clean. The unconfirmed file is removed.
        let saved = scratch.0.join("saved.cliptit.json");
        engine
            .execute_json(json!({"command":"save_project","path":saved}))
            .unwrap();
        let status = engine.flush_recovery().unwrap();
        assert_eq!(status.written_revision, None);
        assert!(!path.exists());
        assert!(!engine.lock().recovery.as_ref().unwrap().unconfirmed);
    }

    #[test]
    fn directory_sync_failure_during_recovery_keeps_the_orphan() {
        let scratch = Scratch::new();
        let (session_id, orphan_path) = orphan(&scratch);
        let observer = engine(&scratch);
        fail_directory_sync(true);
        let result = recover(&observer, &session_id);
        fail_directory_sync(false);
        assert_eq!(result["orphan_removed"], false);
        assert!(result["error"].as_str().unwrap().contains("was replaced"));
        assert!(orphan_path.exists());
        assert_eq!(observer.snapshot().project.markers[0].label, "Recovered");
    }

    #[test]
    fn replacement_before_the_checkpoint_keeps_the_orphan() {
        let scratch = Scratch::new();
        let (session_id, orphan_path) = orphan(&scratch);
        let observer = engine(&scratch);
        let other = observer.clone();
        on_stage(Stage::Imported, move || replace(&other, "source-b"));
        let result = recover(&observer, &session_id);
        assert_eq!(result["orphan_removed"], false);
        assert!(result["error"].as_str().unwrap().contains("was kept"));
        // This session checkpointed B. A is still recoverable.
        let own: SnapshotFile = read_limited(&own_snapshot(&observer)).unwrap();
        assert_eq!(own.project.id, "source-b");
        let orphan: SnapshotFile = read_limited(&orphan_path).unwrap();
        assert_eq!(orphan.project.markers[0].label, "Recovered");
    }

    #[test]
    fn replacement_after_the_checkpoint_keeps_the_orphan() {
        let scratch = Scratch::new();
        let (session_id, orphan_path) = orphan(&scratch);
        let observer = engine(&scratch);
        let other = observer.clone();
        on_stage(Stage::Checkpointed, move || {
            replace(&other, "source-b");
            other.flush_recovery().unwrap();
        });
        let result = recover(&observer, &session_id);
        assert_eq!(result["orphan_removed"], false);
        assert_eq!(observer.snapshot().project.id, "source-b");
        let own: SnapshotFile = read_limited(&own_snapshot(&observer)).unwrap();
        assert_eq!(own.project.id, "source-b");
        assert!(orphan_path.exists());
    }

    #[test]
    fn reused_source_id_replacement_keeps_the_orphan() {
        let scratch = Scratch::new();
        let (session_id, orphan_path) = orphan(&scratch);
        let observer = engine(&scratch);
        let other = observer.clone();
        // Same source ID as the recovered project, but a new generation.
        on_stage(Stage::Imported, move || replace(&other, "source-a"));
        let result = recover(&observer, &session_id);
        assert_eq!(result["orphan_removed"], false);
        assert!(observer.snapshot().project.markers.is_empty());
        assert!(orphan_path.exists());
    }

    #[test]
    fn edits_during_recovery_are_checkpointed_and_retire_the_orphan() {
        let scratch = Scratch::new();
        let (session_id, orphan_path) = orphan(&scratch);
        let observer = engine(&scratch);
        let other = observer.clone();
        on_stage(Stage::Imported, move || add_marker(&other, 3_000, "Edit"));
        let result = recover(&observer, &session_id);
        assert_eq!(result["orphan_removed"], true);
        assert!(result["error"].is_null());
        assert!(!orphan_path.exists());
        assert!(
            !orphan_path
                .with_file_name(format!("{session_id}{LOCK_SUFFIX}"))
                .exists()
        );
        let own: SnapshotFile = read_limited(&own_snapshot(&observer)).unwrap();
        let labels: Vec<_> = own
            .project
            .markers
            .iter()
            .map(|m| m.label.as_str())
            .collect();
        assert_eq!(labels, ["Recovered", "Edit"]);
    }
}
