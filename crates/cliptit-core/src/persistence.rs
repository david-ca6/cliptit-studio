use crate::{CoreError, ErrorCode, MAX_PROJECT_BYTES, Project, SubtitlePreset, validate_presets};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

const MAX_SETTINGS_BYTES: u64 = 64 * 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub scripting_api_enabled: bool,
    pub scripting_api_port: u16,
    pub follow_playhead: bool,
    pub chat_delay_ms: i64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub subtitle_presets: Arc<Vec<SubtitlePreset>>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            scripting_api_enabled: false,
            scripting_api_port: 0,
            follow_playhead: true,
            chat_delay_ms: 0,
            subtitle_presets: Arc::default(),
        }
    }
}

impl Settings {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, CoreError> {
        match read_json(path.as_ref(), MAX_SETTINGS_BYTES) {
            Ok(value) => {
                let settings: Self = serde_json::from_value(value)?;
                settings.validate()?;
                Ok(settings)
            }
            Err(error) if error.code == ErrorCode::NotFound => Ok(Self::default()),
            Err(error) => Err(error),
        }
    }

    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), CoreError> {
        self.validate()?;
        atomic_json(path.as_ref(), self)
    }

    pub(crate) fn validate(&self) -> Result<(), CoreError> {
        validate_presets(&self.subtitle_presets)?;
        // Leave room for changes to the other preferences, including the signed delay.
        let largest = Self {
            scripting_api_enabled: false,
            scripting_api_port: u16::MAX,
            follow_playhead: false,
            chat_delay_ms: i64::MIN,
            subtitle_presets: self.subtitle_presets.clone(),
        };
        if pretty_size(&largest)? > MAX_SETTINGS_BYTES {
            return Err(CoreError::validation(
                "No space for more subtitle presets in settings.",
            ));
        }
        Ok(())
    }
}

pub fn default_settings_path() -> PathBuf {
    #[cfg(target_os = "macos")]
    let base = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Library/Application Support");
    #[cfg(target_os = "windows")]
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir)
                .join(".config")
        });
    base.join("cliptit-studio/settings.json")
}

pub(crate) fn read_json(path: &Path, limit: u64) -> Result<serde_json::Value, CoreError> {
    let file = File::open(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            CoreError::new(
                ErrorCode::NotFound,
                format!("File not found: {}", path.display()),
            )
        } else {
            error.into()
        }
    })?;
    if file.metadata()?.len() > limit {
        return Err(CoreError::new(
            ErrorCode::RequestTooLarge,
            format!("File exceeds {limit} bytes"),
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(CoreError::new(
            ErrorCode::RequestTooLarge,
            format!("File exceeds {limit} bytes"),
        ));
    }
    Ok(serde_json::from_slice(&bytes)?)
}

pub(crate) fn atomic_json(path: &Path, value: &impl Serialize) -> Result<(), CoreError> {
    atomic_json_with(path, value, true, u64::MAX).map_err(CoreError::from)
}

/// Write a large machine-only file without pretty-printing it. The complete
/// file, including its final newline, must fit in `limit` bytes. A larger
/// value fails before the rename, so the previous file stays in place.
pub(crate) fn atomic_json_bounded(
    path: &Path,
    value: &impl Serialize,
    limit: u64,
) -> Result<(), AtomicWriteError> {
    atomic_json_with(path, value, false, limit)
}

/// A failed atomic replacement.
#[derive(Debug)]
pub(crate) struct AtomicWriteError {
    pub(crate) error: CoreError,
    /// True when the new file was already renamed over the target, but the
    /// directory sync failed. The target can hold either version after a crash.
    pub(crate) replaced: bool,
}

impl From<AtomicWriteError> for CoreError {
    fn from(error: AtomicWriteError) -> Self {
        error.error
    }
}

/// Counts streamed bytes and refuses the write that would pass `limit`.
struct LimitedWriter<W> {
    inner: W,
    written: u64,
    limit: u64,
    exceeded: bool,
}

impl<W: Write> Write for LimitedWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let remaining = self.limit.saturating_sub(self.written);
        if buf.len() as u64 > remaining {
            self.exceeded = true;
            return Err(std::io::Error::other("size limit exceeded"));
        }
        let count = self.inner.write(buf)?;
        self.written += count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

// Count the exact pretty JSON bytes, including the final newline, without
// allocating a second project. Source arrays only change on a source revision.
// Measuring the two editable fields at the same nesting depth keeps the count
// exact when the first sequence is added or the last one is removed.
#[derive(Default)]
pub(crate) struct SaveBudget {
    source: Option<(u64, u64)>,
}

#[derive(Serialize)]
struct Edits<'a> {
    markers: &'a [crate::Marker],
    #[serde(skip_serializing_if = "std::collections::HashMap::is_empty")]
    sequences: &'a std::collections::HashMap<String, crate::Sequence>,
}

fn pretty_size(value: &impl Serialize) -> Result<u64, CoreError> {
    let mut writer = LimitedWriter {
        inner: std::io::sink(),
        written: 0,
        limit: u64::MAX,
        exceeded: false,
    };
    serde_json::to_writer_pretty(&mut writer, value)?;
    Ok(writer.written + 1)
}

impl SaveBudget {
    fn size(&mut self, project: &Project, revision: u64) -> Result<u64, CoreError> {
        let edits = pretty_size(&Edits {
            markers: &project.markers,
            sequences: &project.sequences,
        })?;
        let source = match self.source {
            Some((cached, bytes)) if cached == revision => bytes,
            _ => {
                let bytes = pretty_size(project)? - edits;
                self.source = Some((revision, bytes));
                bytes
            }
        };
        Ok(source + edits)
    }
    pub(crate) fn check(&mut self, project: &Project, revision: u64) -> Result<(), CoreError> {
        if self.size(project, revision)? > MAX_PROJECT_BYTES {
            return Err(CoreError::new(
                ErrorCode::RequestTooLarge,
                "This edit would exceed the project save limit. Remove unused clips first.",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
thread_local! {
    static FAIL_DIRECTORY_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Make directory syncs on this thread fail. Unit tests only.
#[cfg(test)]
pub(crate) fn fail_directory_sync(fail: bool) {
    FAIL_DIRECTORY_SYNC.with(|cell| cell.set(fail));
}

/// Persist a rename in `directory`.
#[cfg(unix)]
fn sync_directory(directory: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if FAIL_DIRECTORY_SYNC.with(std::cell::Cell::get) {
        return Err(std::io::Error::other("injected directory sync failure"));
    }
    match File::open(directory).and_then(|directory| directory.sync_all()) {
        // fsync(2) reports EINVAL, ENOTSUP, or EOPNOTSUPP when a file system
        // cannot synchronize a directory. That is a platform limit, not a
        // lost write, so the rename stands as the best available durability.
        Err(error)
            if error.raw_os_error().is_some_and(|code| {
                code == libc::EINVAL || code == libc::ENOTSUP || code == libc::EOPNOTSUPP
            }) =>
        {
            Ok(())
        }
        result => result,
    }
}

/// The standard library cannot open a directory handle here. The rename is
/// the durability point on these platforms.
#[cfg(not(unix))]
fn sync_directory(_directory: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if FAIL_DIRECTORY_SYNC.with(std::cell::Cell::get) {
        return Err(std::io::Error::other("injected directory sync failure"));
    }
    Ok(())
}

fn atomic_json_with(
    path: &Path,
    value: &impl Serialize,
    pretty: bool,
    limit: u64,
) -> Result<(), AtomicWriteError> {
    let failed = |error: CoreError| AtomicWriteError {
        error,
        replaced: false,
    };
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|error| failed(error.into()))?;
    let file_name = path
        .file_name()
        .ok_or_else(|| failed(CoreError::validation("A file path is required")))?
        .to_string_lossy();
    let temporary = parent.join(format!(
        ".{file_name}.{}.tmp",
        crate::model::random_id().map_err(failed)?
    ));
    let written = (|| -> Result<(), CoreError> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        let mut writer = LimitedWriter {
            inner: BufWriter::new(file),
            written: 0,
            limit,
            exceeded: false,
        };
        let serialized = if pretty {
            serde_json::to_writer_pretty(&mut writer, value)
        } else {
            serde_json::to_writer(&mut writer, value)
        }
        .map_err(CoreError::from)
        .and_then(|()| writer.write_all(b"\n").map_err(CoreError::from));
        if writer.exceeded {
            return Err(CoreError::new(
                ErrorCode::RequestTooLarge,
                format!(
                    "{} would exceed {limit} bytes. The previous file was kept.",
                    path.display()
                ),
            ));
        }
        serialized?;
        let file = writer
            .inner
            .into_inner()
            .map_err(|error| CoreError::from(error.into_error()))?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if let Err(error) = written {
        let _ = fs::remove_file(&temporary);
        return Err(failed(error));
    }
    // Persist the rename itself. The new file is already in place here.
    sync_directory(parent).map_err(|error| AtomicWriteError {
        error: CoreError::new(
            ErrorCode::Io,
            format!(
                "{} was replaced, but its directory could not be synchronized, so the change may not survive a crash: {error}",
                path.display()
            ),
        ),
        replaced: true,
    })
}

impl Project {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, CoreError> {
        let project: Self = serde_json::from_value(read_json(path.as_ref(), MAX_PROJECT_BYTES)?)?;
        project.validate()?;
        Ok(project)
    }

    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), CoreError> {
        self.validate()?;
        atomic_json_with(path.as_ref(), self, true, MAX_PROJECT_BYTES).map_err(CoreError::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "cliptit-persistence-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn names(&self) -> Vec<String> {
            let mut names: Vec<_> = fs::read_dir(&self.0)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn edit_save_budget_matches_disk_size_and_rejects_without_history_changes() {
        let engine = crate::Engine::demo();
        let mut project = engine.snapshot().project;
        let mut budget = SaveBudget::default();
        assert_eq!(
            budget.size(&project, 1).unwrap(),
            pretty_size(&project).unwrap()
        );
        project.sequences.insert(
            "demo-marker-duck".into(),
            crate::Sequence::new(10, 500).unwrap(),
        );
        project.markers[0].label = "escaped\ntext".into();
        assert_eq!(
            budget.size(&project, 1).unwrap(),
            pretty_size(&project).unwrap()
        );
        project.chat.clear();
        assert_eq!(
            budget.size(&project, 2).unwrap(),
            pretty_size(&project).unwrap()
        );
        engine
            .execute_json(
                serde_json::json!({"command":"open_editor","marker_id":"demo-marker-duck"}),
            )
            .unwrap();
        let before = engine.snapshot();
        // Simulate a source with exactly enough space for the existing markers.
        let mut state = engine.lock();
        let remaining = pretty_size(&Edits {
            markers: &state.project.markers,
            sequences: &state.project.sequences,
        })
        .unwrap();
        state.save_budget.source = Some((state.source_revision, MAX_PROJECT_BYTES - remaining));
        drop(state);
        let error=engine.execute_json(serde_json::json!({"command":"editor","action":{"op":"apply","action":{"op":"set_track","track":1,"volume":0.5}}})).unwrap_err();
        assert_eq!(error.code, ErrorCode::RequestTooLarge);
        let after = engine.snapshot();
        assert_eq!(after.project, before.project);
        assert_eq!(after.project_revision, before.project_revision);
        assert!(!after.editor.unwrap().can_undo);
    }

    #[test]
    fn bounded_write_counts_the_complete_file_including_the_newline() {
        let scratch = Scratch::new();
        let path = scratch.0.join("value.json");
        // `{"a":"bcd"}` is 11 bytes. The final newline makes 12.
        let value = serde_json::json!({"a":"bcd"});
        atomic_json_bounded(&path, &value, 12).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"{\"a\":\"bcd\"}\n");

        let larger = serde_json::json!({"a":"bcde"});
        let error = atomic_json_bounded(&path, &larger, 12).unwrap_err();
        assert_eq!(error.error.code, ErrorCode::RequestTooLarge);
        assert!(!error.replaced);
        // The previous readable file stays, and no temporary file is left.
        assert_eq!(fs::read(&path).unwrap(), b"{\"a\":\"bcd\"}\n");
        assert_eq!(scratch.names(), ["value.json"]);

        // Only the newline passes the limit.
        let error = atomic_json_bounded(&path, &value, 11).unwrap_err();
        assert_eq!(error.error.code, ErrorCode::RequestTooLarge);
        assert_eq!(scratch.names(), ["value.json"]);
    }

    #[test]
    fn pretty_project_output_obeys_the_reader_limit_before_replacement() {
        let scratch = Scratch::new();
        let path = scratch.0.join("project.json");
        let value = Project {
            title: "A title with quotes: \"test\"".into(),
            ..Project::default()
        };
        let mut expected = serde_json::to_vec_pretty(&value).unwrap();
        expected.push(b'\n');
        let limit = expected.len() as u64;
        atomic_json_with(&path, &value, true, limit).unwrap();
        assert_eq!(fs::read(&path).unwrap(), expected);
        let larger = Project {
            title: format!("{} more", value.title),
            ..value
        };
        let error = atomic_json_with(&path, &larger, true, limit).unwrap_err();
        assert_eq!(error.error.code, ErrorCode::RequestTooLarge);
        assert!(!error.replaced);
        assert_eq!(fs::read(&path).unwrap(), expected);
        assert_eq!(scratch.names(), ["project.json"]);
    }

    #[test]
    fn directory_sync_failure_is_reported_after_the_rename() {
        let scratch = Scratch::new();
        let path = scratch.0.join("value.json");
        atomic_json_bounded(&path, &1, 64).unwrap();
        fail_directory_sync(true);
        let bounded = atomic_json_bounded(&path, &2, 64);
        let pretty = atomic_json(&scratch.0.join("settings.json"), &Settings::default());
        fail_directory_sync(false);
        let error = bounded.unwrap_err();
        assert!(error.replaced);
        assert_eq!(error.error.code, ErrorCode::Io);
        assert!(error.error.message.contains("was replaced"));
        assert_eq!(fs::read(&path).unwrap(), b"2\n");
        assert!(
            pretty
                .unwrap_err()
                .message
                .contains("may not survive a crash")
        );
        assert_eq!(scratch.names(), ["settings.json", "value.json"]);
    }
}
