use crate::{CoreError, ErrorCode, MAX_PROJECT_BYTES, Project};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{BufWriter, Read, Write},
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub scripting_api_enabled: bool,
    pub scripting_api_port: u16,
    pub follow_playhead: bool,
    pub chat_delay_ms: i64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            scripting_api_enabled: false,
            scripting_api_port: 0,
            follow_playhead: true,
            chat_delay_ms: 0,
        }
    }
}

impl Settings {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, CoreError> {
        match read_json(path.as_ref(), 64 * 1_024) {
            Ok(value) => Ok(serde_json::from_value(value)?),
            Err(error) if error.code == ErrorCode::NotFound => Ok(Self::default()),
            Err(error) => Err(error),
        }
    }

    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), CoreError> {
        atomic_json(path.as_ref(), self)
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
    atomic_json_with(path, value, true)
}

/// Write a large machine-only file without pretty-printing it.
pub(crate) fn atomic_json_compact(path: &Path, value: &impl Serialize) -> Result<(), CoreError> {
    atomic_json_with(path, value, false)
}

fn atomic_json_with(path: &Path, value: &impl Serialize, pretty: bool) -> Result<(), CoreError> {
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .ok_or_else(|| CoreError::validation("A file path is required"))?
        .to_string_lossy();
    let temporary = parent.join(format!(".{file_name}.{}.tmp", crate::model::random_id()?));
    let result = (|| {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        let mut writer = BufWriter::new(file);
        if pretty {
            serde_json::to_writer_pretty(&mut writer, value)?;
        } else {
            serde_json::to_writer(&mut writer, value)?;
        }
        writer.write_all(b"\n")?;
        let file = writer
            .into_inner()
            .map_err(|error| CoreError::from(error.into_error()))?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        // Persist the rename itself. Some platforms cannot open a directory.
        #[cfg(unix)]
        if let Ok(directory) = File::open(parent) {
            let _ = directory.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

impl Project {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, CoreError> {
        let project: Self = serde_json::from_value(read_json(path.as_ref(), MAX_PROJECT_BYTES)?)?;
        project.validate()?;
        Ok(project)
    }

    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), CoreError> {
        self.validate()?;
        atomic_json(path.as_ref(), self)
    }
}
