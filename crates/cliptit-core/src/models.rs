//! Local model discovery, selection, and consented provisioning.
//!
//! Discovery reads only bounded known roots and validates model metadata
//! before it offers a file. Nothing here downloads weights unless a caller
//! passes an explicit user consent. Downloads use a pinned catalog source,
//! an argument array, atomic staging, and size and checksum verification.

use crate::{
    CoreError, ErrorCode, HelperConfig,
    persistence::{atomic_json, read_json},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, UNIX_EPOCH},
};

/// What a model does in the preparation pipeline.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelRole {
    /// Word-timed speech recognition through the native GGUF helper.
    Asr,
    /// YAMNet audio class bands through the Python helper.
    AudioClasses,
}

impl ModelRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Asr => "asr",
            Self::AudioClasses => "audio_classes",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelFormat {
    Gguf,
    SavedModel,
}

/// One supported model. GGUF records mirror the pinned HEX artifacts that
/// `cliptit-asr` validates. Sizes are exact for GGUF files.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct CatalogModel {
    pub id: &'static str,
    pub role: ModelRole,
    pub name: &'static str,
    /// Value for the native helper `--family` argument, or the helper model.
    pub family: &'static str,
    pub format: ModelFormat,
    pub architecture: &'static str,
    pub variant: &'static str,
    pub filename: &'static str,
    pub url: &'static str,
    /// Exact size for GGUF files. Approximate archive size for YAMNet.
    pub bytes: u64,
    pub bytes_exact: bool,
    pub sha256: Option<&'static str>,
    pub license: &'static str,
    pub license_url: &'static str,
    pub languages: &'static str,
    /// Offered for one-time setup downloads.
    pub downloadable: bool,
}

pub const CATALOG: &[CatalogModel] = &[
    CatalogModel {
        id: "cohere-transcribe-2.0-nano",
        role: ModelRole::Asr,
        name: "Cohere Transcribe 2 Nano (GGUF Q8_0)",
        family: "cohere-transcribe-2-nano",
        format: ModelFormat::Gguf,
        architecture: "cohere_v2",
        variant: "cohere-transcribe-2.0-nano",
        filename: "cohere-transcribe-2.0-nano-Q8_0.gguf",
        url: "https://huggingface.co/handy-computer/cohere-transcribe-2.0-nano-gguf/resolve/e964315c3683c5c767418452ccce0819f455ac11/cohere-transcribe-2.0-nano-Q8_0.gguf",
        bytes: 527_797_280,
        bytes_exact: true,
        sha256: Some("2afb16bce03e75f2c25aefc3dbc0eaba8734a98a6ddb3bba50147d6b6fcbcd89"),
        license: "Apache-2.0",
        license_url: "https://www.apache.org/licenses/LICENSE-2.0",
        languages: "14 languages, including English, Japanese, Korean, and Chinese",
        downloadable: true,
    },
    CatalogModel {
        id: "parakeet-tdt-0.6b-v3",
        role: ModelRole::Asr,
        name: "Parakeet TDT 0.6B v3 (GGUF Q8_0)",
        family: "parakeet",
        format: ModelFormat::Gguf,
        architecture: "parakeet",
        variant: "tdt-0.6b-v3",
        filename: "parakeet-tdt-0.6b-v3-Q8_0.gguf",
        url: "https://huggingface.co/handy-computer/parakeet-tdt-0.6b-v3-gguf/resolve/85ac09ea12fc4b1112fa76810059364bc6adc9de/parakeet-tdt-0.6b-v3-Q8_0.gguf",
        bytes: 739_508_576,
        bytes_exact: true,
        sha256: Some("5859f77944efcd8eafa23a6350731960b2b55b2203df51f319665c807d802cc7"),
        license: "CC BY 4.0",
        license_url: "https://creativecommons.org/licenses/by/4.0/",
        languages: "25 European languages",
        downloadable: true,
    },
    CatalogModel {
        id: "cohere-transcribe-2.0",
        role: ModelRole::Asr,
        name: "Cohere Transcribe 2 (GGUF Q8_0)",
        family: "cohere-transcribe-2",
        format: ModelFormat::Gguf,
        architecture: "cohere_v2",
        variant: "cohere-transcribe-2.0",
        filename: "cohere-transcribe-2.0-Q8_0.gguf",
        url: "https://huggingface.co/handy-computer/cohere-transcribe-2.0-gguf/resolve/c5ee570b152bafdede71a08da15a10526d889209/cohere-transcribe-2.0-Q8_0.gguf",
        bytes: 2_352_361_856,
        bytes_exact: true,
        sha256: Some("5541edf296d1c2eac72aa299d653ad750dc1161c8986e1a3df560c3f1507d9ca"),
        license: "Apache-2.0",
        license_url: "https://www.apache.org/licenses/LICENSE-2.0",
        languages: "14 languages, including English, Japanese, Korean, and Chinese",
        downloadable: true,
    },
    CatalogModel {
        id: "parakeet-tdt-0.6b-v2",
        role: ModelRole::Asr,
        name: "Parakeet TDT 0.6B v2 (GGUF Q8_0)",
        family: "parakeet",
        format: ModelFormat::Gguf,
        architecture: "parakeet",
        variant: "tdt-0.6b-v2",
        filename: "parakeet-tdt-0.6b-v2-Q8_0.gguf",
        url: "https://huggingface.co/handy-computer/parakeet-tdt-0.6b-v2-gguf/resolve/07cee0616125a08ef619729bb47f40ef747e4bc4/parakeet-tdt-0.6b-v2-Q8_0.gguf",
        bytes: 729_574_912,
        bytes_exact: true,
        sha256: Some("f0d0e99cebb6d3b83f1f7069b82b5d3c2e39a54545b0da039cb4bafd9c4e5caa"),
        license: "CC BY 4.0",
        license_url: "https://creativecommons.org/licenses/by/4.0/",
        languages: "English",
        downloadable: false,
    },
    CatalogModel {
        id: "parakeet-unified-en-0.6b",
        role: ModelRole::Asr,
        name: "Parakeet Unified English 0.6B (GGUF Q8_0)",
        family: "parakeet",
        format: ModelFormat::Gguf,
        architecture: "parakeet",
        variant: "unified-en-0.6b",
        filename: "parakeet-unified-en-0.6b-Q8_0.gguf",
        url: "https://huggingface.co/handy-computer/parakeet-unified-en-0.6b-gguf/resolve/7e948f21b7bdbac698d3318db9d350f1096f3b6c/parakeet-unified-en-0.6b-Q8_0.gguf",
        bytes: 731_357_568,
        bytes_exact: true,
        sha256: Some("4b50b6dd862bf6e346929aaf4f5eaacec003bfa3f56462d6c874b41ef2f38795"),
        license: "NVIDIA Open Model License",
        license_url: "https://www.nvidia.com/en-us/agreements/enterprise-software/nvidia-open-model-license/",
        languages: "English",
        downloadable: false,
    },
    CatalogModel {
        id: "yamnet-1",
        role: ModelRole::AudioClasses,
        name: "Google YAMNet v1 (TensorFlow SavedModel)",
        family: "yamnet",
        format: ModelFormat::SavedModel,
        architecture: "yamnet",
        variant: "1",
        filename: "yamnet-1",
        url: "https://tfhub.dev/google/yamnet/1?tf-hub-format=compressed",
        bytes: 17_000_000,
        bytes_exact: false,
        sha256: None,
        license: "Apache-2.0",
        license_url: "https://www.apache.org/licenses/LICENSE-2.0",
        languages: "521 AudioSet classes",
        downloadable: true,
    },
];

/// Default automatic ASR choice. Cohere 2 Nano covers English, Japanese,
/// Korean, and Chinese with native word timestamps at a modest size.
const ASR_PREFERENCE: &[&str] = &[
    "cohere-transcribe-2.0-nano",
    "parakeet-tdt-0.6b-v3",
    "cohere-transcribe-2.0",
    "parakeet-unified-en-0.6b",
    "parakeet-tdt-0.6b-v2",
];

pub fn catalog_model(id: &str) -> Option<&'static CatalogModel> {
    CATALOG.iter().find(|model| model.id == id)
}

/// Map a user or API model name to the set of acceptable catalog models.
/// Returns None for "any ASR model". Parakeet requests never match Cohere.
pub fn asr_candidates(requested: Option<&str>) -> Result<Option<Vec<&'static str>>, CoreError> {
    let Some(name) = requested.map(str::trim).filter(|name| !name.is_empty()) else {
        return Ok(None);
    };
    let ids: &[&str] = match name.to_ascii_lowercase().as_str() {
        "auto" => return Ok(None),
        "cohere-transcribe-2-nano"
        | "cohere-transcribe-2.0-nano"
        | "cohere2-nano"
        | "cohere-nano"
        | "cohere-v2-nano"
        | "coherelabs/cohere-transcribe-2.0-nano" => &["cohere-transcribe-2.0-nano"],
        "cohere-transcribe-2"
        | "cohere-transcribe-2.0"
        | "cohere2"
        | "cohere-v2"
        | "coherelabs/cohere-transcribe-2.0" => &["cohere-transcribe-2.0"],
        "parakeet-v3" | "parakeet-tdt-0.6b-v3" | "nvidia/parakeet-tdt-0.6b-v3" => {
            &["parakeet-tdt-0.6b-v3"]
        }
        "parakeet-v2" | "parakeet-tdt-0.6b-v2" => &["parakeet-tdt-0.6b-v2"],
        "parakeet-unified-en" | "parakeet-unified-en-0.6b" => &["parakeet-unified-en-0.6b"],
        "parakeet" => &[
            "parakeet-tdt-0.6b-v3",
            "parakeet-unified-en-0.6b",
            "parakeet-tdt-0.6b-v2",
        ],
        other => {
            return Err(CoreError::validation(format!(
                "Unknown ASR model {other:?}. Use auto, cohere-transcribe-2.0-nano, cohere-transcribe-2.0, or parakeet-tdt-0.6b-v3."
            )));
        }
    };
    Ok(Some(ids.to_vec()))
}

/// Where the model store and its selection file live.
#[derive(Clone, Debug, Default)]
pub struct ModelConfig {
    /// Application data directory. Downloads go to `<dir>/models`, and the
    /// selection is kept in `<dir>/models.json`. None disables persistence.
    pub app_dir: Option<PathBuf>,
    /// Extra roots from the host, such as `CLIPTIT_MODEL_DIRS`.
    pub extra_roots: Vec<PathBuf>,
    /// Skip roots owned by other applications and caches. Tests use this.
    pub skip_shared_roots: bool,
}

impl ModelConfig {
    pub fn new(app_dir: impl Into<PathBuf>) -> Self {
        Self {
            app_dir: Some(app_dir.into()),
            ..Self::default()
        }
    }

    pub fn store_dir(&self) -> Option<PathBuf> {
        self.app_dir.as_ref().map(|dir| dir.join("models"))
    }

    fn registry_path(&self) -> Option<PathBuf> {
        self.app_dir.as_ref().map(|dir| dir.join("models.json"))
    }

    fn load_registry(&self) -> Registry {
        self.registry_path()
            .and_then(|path| read_json(&path, 256 * 1_024).ok())
            .and_then(|value| serde_json::from_value::<Registry>(value).ok())
            .filter(|registry| registry.format_version == 1)
            .unwrap_or_default()
    }

    /// Serialize registry read-modify-write updates across threads and
    /// processes with a short exclusive lock beside `models.json`.
    fn update_registry<T>(
        &self,
        mutate: impl FnOnce(&mut Registry) -> Result<T, CoreError>,
    ) -> Result<T, CoreError> {
        let path = self.registry_path().ok_or_else(|| {
            CoreError::new(
                ErrorCode::Unsupported,
                "This engine has no application data directory for model selection",
            )
        })?;
        let parent = path
            .parent()
            .ok_or_else(|| CoreError::validation("Model selection path has no parent directory"))?;
        fs::create_dir_all(parent)?;
        // Keep this lock file in place. Removing it could detach an active lock
        // from the path used by another application process.
        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(parent.join(".models.lock"))?;
        lock_exclusive(&lock_file)?;
        let _lock = FileLockGuard(lock_file);
        let mut registry = self.load_registry();
        let before = registry.clone();
        let output = mutate(&mut registry)?;
        if registry != before {
            atomic_json(&path, &registry)?;
        }
        Ok(output)
    }

    /// Bounded known roots, in priority order, without duplicates.
    pub fn roots(&self) -> Vec<ModelRoot> {
        let registry = self.load_registry();
        self.roots_with_registry(&registry)
    }

    fn roots_with_registry(&self, registry: &Registry) -> Vec<ModelRoot> {
        let mut roots = Vec::new();
        if let Some(store) = self.store_dir() {
            roots.push(ModelRoot::new(store, "cliptit"));
        }
        for root in &self.extra_roots {
            roots.push(ModelRoot::new(root.clone(), "environment"));
        }
        for root in &registry.roots {
            roots.push(ModelRoot::new(root.clone(), "user"));
        }
        if !self.skip_shared_roots {
            for (path, source) in shared_roots() {
                roots.push(ModelRoot::new(path, source));
            }
        }
        let mut seen = HashSet::new();
        roots.retain(|root| seen.insert(root.path.clone()));
        roots.truncate(MAX_ROOTS);
        roots
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct ModelRoot {
    pub path: PathBuf,
    pub source: &'static str,
}

impl ModelRoot {
    fn new(path: PathBuf, source: &'static str) -> Self {
        Self { path, source }
    }
}

/// Roots that other local tools maintain. Each is scanned with the same
/// bounds and validation as user roots.
fn shared_roots() -> Vec<(PathBuf, &'static str)> {
    let mut roots = Vec::new();
    let home =
        std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    if let Some(home) = &home
        && cfg!(target_os = "macos")
    {
        roots.push((home.join("Library/Application Support/hex/models"), "hex"));
    }
    let hf_hub = std::env::var_os("HF_HUB_CACHE")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HF_HOME").map(|home| PathBuf::from(home).join("hub")))
        .or_else(|| {
            home.as_ref()
                .map(|home| home.join(".cache/huggingface/hub"))
        });
    if let Some(hub) = hf_hub {
        // Only the pinned GGUF repositories, never the whole cache.
        for model in CATALOG
            .iter()
            .filter(|model| model.format == ModelFormat::Gguf)
        {
            if let Some(repo) = model
                .url
                .strip_prefix("https://huggingface.co/")
                .and_then(|tail| tail.split("/resolve/").next())
            {
                roots.push((
                    hub.join(format!("models--{}", repo.replace('/', "--"))),
                    "huggingface",
                ));
            }
        }
    }
    let tfhub = std::env::var_os("TFHUB_CACHE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("tfhub_modules"));
    roots.push((tfhub, "tfhub"));
    roots
}

const MAX_ROOTS: usize = 32;
const MAX_SCAN_DEPTH: usize = 5;
const MAX_SCAN_ENTRIES: usize = 4_000;
const MAX_REJECTED: usize = 20;

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
struct Registry {
    format_version: u32,
    roots: Vec<PathBuf>,
    asr: Option<Selection>,
    audio_classes: Option<Selection>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Selection {
    model_id: String,
    path: PathBuf,
    bytes: u64,
    modified_ms: u64,
}

impl Registry {
    fn selection(&self, role: ModelRole) -> Option<&Selection> {
        match role {
            ModelRole::Asr => self.asr.as_ref(),
            ModelRole::AudioClasses => self.audio_classes.as_ref(),
        }
    }
    fn select(&mut self, role: ModelRole, selection: Option<Selection>) {
        self.format_version = 1;
        match role {
            ModelRole::Asr => self.asr = selection,
            ModelRole::AudioClasses => self.audio_classes = selection,
        }
    }
}

/// A validated local model.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LocalModel {
    pub model_id: String,
    pub role: ModelRole,
    pub family: String,
    pub path: PathBuf,
    pub bytes: u64,
    /// "metadata" or "sha256". Discovery validates metadata only.
    pub verified: &'static str,
    pub license: String,
    #[serde(skip)]
    modified_ms: u64,
}

impl LocalModel {
    fn selection(&self) -> Selection {
        Selection {
            model_id: self.model_id.clone(),
            path: self.path.clone(),
            bytes: self.bytes,
            modified_ms: self.modified_ms,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct RejectedModel {
    pub path: PathBuf,
    pub reason: String,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Discovery {
    pub models: Vec<LocalModel>,
    pub rejected: Vec<RejectedModel>,
    pub truncated_roots: Vec<PathBuf>,
}

fn modified_ms(metadata: &fs::Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |time| time.as_millis().min(u128::from(u64::MAX)) as u64)
}

// Release the lock explicitly before closing our handle. A concurrently
// spawned child can briefly inherit a duplicate before its exec closes it.
struct FileLockGuard(File);

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn lock_exclusive(file: &File) -> std::io::Result<()> {
    loop {
        match file.lock() {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Open only a regular file without blocking on FIFOs or special devices.
fn open_regular_file(path: &Path) -> Result<(File, fs::Metadata), CoreError> {
    let metadata = fs::metadata(path)?;
    if !metadata.is_file() {
        return Err(CoreError::validation(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let opened = file.metadata()?;
    if !opened.is_file() {
        return Err(CoreError::validation(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    Ok((file, opened))
}

/// Scan all known roots with fixed depth and entry limits.
#[cfg(test)]
fn discover(config: &ModelConfig) -> Discovery {
    discover_roots(&config.roots(), MAX_SCAN_ENTRIES)
}

#[cfg(test)]
thread_local! {
    static TEST_DISCOVER_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn discover_roots(roots: &[ModelRoot], entry_budget: usize) -> Discovery {
    #[cfg(test)]
    TEST_DISCOVER_CALLS.with(|count| count.set(count.get() + 1));
    let mut discovery = Discovery::default();
    let mut seen = HashSet::new();
    for root in roots {
        let mut budget = entry_budget;
        let mut truncated = false;
        scan(
            &root.path,
            0,
            &mut budget,
            &mut truncated,
            &mut discovery,
            &mut seen,
        );
        if truncated {
            discovery.truncated_roots.push(root.path.clone());
        }
    }
    discovery
}

fn scan(
    dir: &Path,
    depth: usize,
    budget: &mut usize,
    truncated: &mut bool,
    discovery: &mut Discovery,
    seen: &mut HashSet<PathBuf>,
) {
    if depth > MAX_SCAN_DEPTH {
        return;
    }
    if *budget == 0 {
        *truncated = true;
        return;
    }
    if dir.join("saved_model.pb").is_file() {
        // Check this folder as a SavedModel, then keep scanning bounded
        // siblings so an invalid or colocated saved_model.pb never hides them.
        consider(dir, discovery, seen);
    }
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    let mut entries = Vec::with_capacity((*budget).min(256));
    let mut dir_overflowed = false;
    for (seen_here, item) in read_dir.enumerate() {
        if seen_here >= *budget {
            dir_overflowed = true;
            break;
        }
        if let Ok(entry) = item {
            entries.push(entry);
        }
    }
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if *budget == 0 {
            *truncated = true;
            return;
        }
        *budget -= 1;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            // Never follow directory links. This bounds the walk and avoids loops.
            scan(&path, depth + 1, budget, truncated, discovery, seen);
        } else if path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("gguf"))
        {
            // Hugging Face snapshots link files to blobs. Follow file links only.
            consider(&path, discovery, seen);
        }
    }
    if dir_overflowed {
        *truncated = true;
        *budget = 0;
    }
}

fn consider(path: &Path, discovery: &mut Discovery, seen: &mut HashSet<PathBuf>) {
    let Ok(canonical) = fs::canonicalize(path) else {
        return;
    };
    if !seen.insert(canonical.clone()) {
        return;
    }
    match validate_path(&canonical) {
        Ok(model) => discovery.models.push(model),
        Err(error) if discovery.rejected.len() < MAX_REJECTED => {
            discovery.rejected.push(RejectedModel {
                path: canonical,
                reason: error.message,
            })
        }
        Err(_) => {}
    }
}

/// Validate one GGUF file or YAMNet SavedModel directory.
pub fn validate_path(path: &Path) -> Result<LocalModel, CoreError> {
    let path = fs::canonicalize(path).map_err(|error| {
        CoreError::new(
            ErrorCode::NotFound,
            format!("Model path not found: {}: {error}", path.display()),
        )
    })?;
    let metadata = fs::metadata(&path)?;
    if metadata.is_dir() {
        validate_yamnet(&path, modified_ms(&metadata))
    } else if metadata.is_file() {
        validate_gguf(&path, &metadata)
    } else {
        Err(CoreError::validation(format!(
            "{} is not a regular file or directory",
            path.display()
        )))
    }
}

fn validate_gguf(path: &Path, metadata: &fs::Metadata) -> Result<LocalModel, CoreError> {
    let header = read_gguf_header(path)?;
    let model = CATALOG
        .iter()
        .find(|model| {
            model.format == ModelFormat::Gguf
                && model.architecture == header.architecture
                && model.variant == header.variant
        })
        .ok_or_else(|| {
            CoreError::new(
                ErrorCode::Unsupported,
                format!(
                    "GGUF model {}/{} is not a supported word-timestamp ASR model",
                    header.architecture, header.variant
                ),
            )
        })?;
    if model.bytes_exact && metadata.len() != model.bytes {
        return Err(CoreError::validation(format!(
            "{} has {} bytes; the pinned {} file has {} bytes",
            path.display(),
            metadata.len(),
            model.id,
            model.bytes
        )));
    }
    Ok(LocalModel {
        model_id: model.id.into(),
        role: model.role,
        family: model.family.into(),
        path: path.to_path_buf(),
        bytes: metadata.len(),
        verified: if verified_marker_matches(path, metadata, model) {
            "sha256"
        } else {
            "metadata"
        },
        license: header.license.unwrap_or_else(|| model.license.into()),
        modified_ms: modified_ms(metadata),
    })
}

/// HEX and this store write `<file>.verified.json` after a full hash check.
/// Trust it only for the pinned hash with an unchanged size and timestamp.
fn verified_marker_matches(path: &Path, metadata: &fs::Metadata, model: &CatalogModel) -> bool {
    let mut marker = path.as_os_str().to_owned();
    marker.push(".verified.json");
    let Ok((file, marker_meta)) = open_regular_file(Path::new(&marker)) else {
        return false;
    };
    if marker_meta.len() > 4_096 {
        return false;
    }
    let mut bytes = Vec::new();
    if file.take(4_097).read_to_end(&mut bytes).is_err() || bytes.len() > 4_096 {
        return false;
    }
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    let modified_ns = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|time| time.as_nanos());
    value["bytes"].as_u64() == Some(metadata.len())
        && model.sha256.is_some_and(|hash| value["sha256"] == hash)
        && value["modified_ns"]
            .as_u64()
            .is_some_and(|ns| Some(u128::from(ns)) == modified_ns)
}

fn validate_yamnet(dir: &Path, modified_ms: u64) -> Result<LocalModel, CoreError> {
    let invalid = |reason: &str| {
        CoreError::validation(format!(
            "{} is not a YAMNet SavedModel: {reason}",
            dir.display()
        ))
    };
    let graph = dir.join("saved_model.pb");
    let graph_meta = fs::metadata(&graph).map_err(|_| invalid("saved_model.pb is missing"))?;
    if !graph_meta.is_file() {
        return Err(invalid("saved_model.pb is not a regular file"));
    }
    let graph_bytes = graph_meta.len();
    if graph_bytes == 0 || graph_bytes > 64 * 1_024 * 1_024 {
        return Err(invalid("saved_model.pb has an unexpected size"));
    }
    let variables = dir.join("variables/variables.index");
    if !variables.is_file() {
        return Err(invalid("variables/variables.index is missing"));
    }
    let class_map = dir.join("assets/yamnet_class_map.csv");
    let (file, _) = open_regular_file(&class_map)
        .map_err(|_| invalid("assets/yamnet_class_map.csv is missing or not a regular file"))?;
    let mut text = String::new();
    file.take(128 * 1_024)
        .read_to_string(&mut text)
        .map_err(|_| invalid("the class map is not UTF-8"))?;
    let mut lines = text.lines();
    if !lines.next().is_some_and(|header| {
        header
            .split(',')
            .any(|field| field.trim() == "display_name")
    }) {
        return Err(invalid("the class map has no display_name column"));
    }
    if lines.filter(|line| !line.trim().is_empty()).count() != 521 {
        return Err(invalid("the class map does not list 521 classes"));
    }
    let mut bytes = graph_bytes;
    if let Ok(entries) = fs::read_dir(dir.join("variables")) {
        for entry in entries.flatten().take(64) {
            bytes += entry
                .metadata()
                .ok()
                .filter(|metadata| metadata.is_file())
                .map_or(0, |metadata| metadata.len());
        }
    }
    let model = catalog_model("yamnet-1").expect("YAMNet catalog entry");
    Ok(LocalModel {
        model_id: model.id.into(),
        role: model.role,
        family: model.family.into(),
        path: dir.to_path_buf(),
        bytes,
        verified: "metadata",
        license: model.license.into(),
        modified_ms,
    })
}

struct GgufHeader {
    architecture: String,
    variant: String,
    license: Option<String>,
}

const GGUF_MAX_KV: u64 = 4_096;
const GGUF_MAX_STRING: u64 = 1_024 * 1_024;
const GGUF_MAX_SCAN_BYTES: u64 = 32 * 1_024 * 1_024;
const GGUF_MAX_ARRAY_ELEMENTS: u64 = 16 * 1_024 * 1_024;
const GGUF_BUFFER_BYTES: usize = 64 * 1_024;

#[derive(Clone, Copy, Eq, PartialEq)]
enum SkipOutcome {
    Skipped,
    BudgetReached,
}

struct GgufReader {
    reader: BufReader<File>,
    pos: u64,
    file_len: u64,
}

impl GgufReader {
    fn open(path: &Path) -> Result<Self, CoreError> {
        let (file, metadata) = open_regular_file(path)?;
        Ok(Self {
            reader: BufReader::with_capacity(GGUF_BUFFER_BYTES, file),
            pos: 0,
            file_len: metadata.len(),
        })
    }

    fn read_exact_bytes(&mut self, buf: &mut [u8]) -> Result<(), CoreError> {
        let end = self
            .pos
            .checked_add(buf.len() as u64)
            .ok_or_else(|| CoreError::validation("GGUF metadata offset overflow"))?;
        if end > self.file_len {
            return Err(CoreError::validation("Unexpected end of GGUF metadata"));
        }
        self.reader.read_exact(buf)?;
        self.pos = end;
        Ok(())
    }

    fn read_u32_header(&mut self) -> Result<u32, CoreError> {
        let mut bytes = [0_u8; 4];
        self.read_exact_bytes(&mut bytes)?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn read_u64_header(&mut self) -> Result<u64, CoreError> {
        let mut bytes = [0_u8; 8];
        self.read_exact_bytes(&mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn read_u32_within_budget(&mut self) -> Result<Option<u32>, CoreError> {
        if self.pos.saturating_add(4) > GGUF_MAX_SCAN_BYTES {
            return Ok(None);
        }
        self.read_u32_header().map(Some)
    }

    fn read_u64_within_budget(&mut self) -> Result<Option<u64>, CoreError> {
        if self.pos.saturating_add(8) > GGUF_MAX_SCAN_BYTES {
            return Ok(None);
        }
        self.read_u64_header().map(Some)
    }

    fn read_string_within_budget(&mut self) -> Result<Option<String>, CoreError> {
        let Some(length) = self.read_u64_within_budget()? else {
            return Ok(None);
        };
        if length > GGUF_MAX_STRING {
            return Err(CoreError::validation("GGUF string exceeds 1 MiB"));
        }
        let end = self
            .pos
            .checked_add(length)
            .ok_or_else(|| CoreError::validation("GGUF metadata offset overflow"))?;
        if end > self.file_len {
            return Err(CoreError::validation("Unexpected end of GGUF metadata"));
        }
        if end > GGUF_MAX_SCAN_BYTES {
            return Ok(None);
        }
        let mut bytes = vec![0_u8; length as usize];
        self.read_exact_bytes(&mut bytes)?;
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| CoreError::validation("GGUF string is not UTF-8"))
    }

    /// Advance `count` bytes without per-token seek or stream_position syscalls.
    fn skip_bytes(&mut self, count: u64) -> Result<SkipOutcome, CoreError> {
        let end = self
            .pos
            .checked_add(count)
            .ok_or_else(|| CoreError::validation("GGUF metadata offset overflow"))?;
        if end > self.file_len {
            return Err(CoreError::validation("Unexpected end of GGUF metadata"));
        }
        if end > GGUF_MAX_SCAN_BYTES {
            return Ok(SkipOutcome::BudgetReached);
        }
        if count == 0 {
            return Ok(SkipOutcome::Skipped);
        }
        if count <= GGUF_BUFFER_BYTES as u64 {
            let mut remaining = count;
            while remaining > 0 {
                let buffered = self.reader.fill_buf()?;
                if buffered.is_empty() {
                    return Err(CoreError::validation("Unexpected end of GGUF metadata"));
                }
                let take = (buffered.len() as u64).min(remaining) as usize;
                self.reader.consume(take);
                self.pos += take as u64;
                remaining -= take as u64;
            }
        } else {
            self.reader.seek_relative(count as i64)?;
            self.pos = end;
        }
        Ok(SkipOutcome::Skipped)
    }
}

fn is_catalog_gguf_architecture(architecture: &str) -> bool {
    CATALOG
        .iter()
        .any(|model| model.format == ModelFormat::Gguf && model.architecture == architecture)
}

fn is_catalog_gguf_variant(variant: &str) -> bool {
    CATALOG
        .iter()
        .any(|model| model.format == ModelFormat::Gguf && model.variant == variant)
}

fn has_catalog_gguf(architecture: &str, variant: &str) -> bool {
    CATALOG.iter().any(|model| {
        model.format == ModelFormat::Gguf
            && model.architecture == architecture
            && model.variant == variant
    })
}

/// Read `general.architecture` and `stt.variant` from GGUF metadata.
/// Arrays are skipped in bounded memory and I/O. Reaching the scan budget
/// after both required keys are read keeps the model with fallback license.
fn read_gguf_header(path: &Path) -> Result<GgufHeader, CoreError> {
    let invalid = |reason: &str| CoreError::validation(format!("{}: {reason}", path.display()));
    let mut reader = GgufReader::open(path)?;
    if reader.file_len < 24 {
        return Err(invalid("file is too short for GGUF"));
    }
    let mut magic = [0_u8; 4];
    reader
        .read_exact_bytes(&mut magic)
        .map_err(|_| invalid("file is too short for GGUF"))?;
    if &magic != b"GGUF" {
        return Err(invalid("missing GGUF magic"));
    }
    let version = reader.read_u32_header()?;
    if !(2..=3).contains(&version) {
        return Err(invalid("unsupported GGUF version"));
    }
    let _tensors = reader.read_u64_header()?;
    let kv_count = reader.read_u64_header()?;
    if kv_count > GGUF_MAX_KV {
        return Err(invalid("too many GGUF metadata entries"));
    }
    let (mut architecture, mut variant, mut license) = (None, None, None);
    let mut budget_reached = false;
    for _ in 0..kv_count {
        if reader.pos >= GGUF_MAX_SCAN_BYTES {
            budget_reached = true;
            break;
        }
        let Some(key) = reader.read_string_within_budget()? else {
            budget_reached = true;
            break;
        };
        let Some(kind) = reader.read_u32_within_budget()? else {
            budget_reached = true;
            break;
        };
        let wanted = matches!(
            key.as_str(),
            "general.architecture" | "stt.variant" | "general.license"
        );
        if kind == 8 && wanted {
            let Some(value) = reader.read_string_within_budget()? else {
                budget_reached = true;
                break;
            };
            match key.as_str() {
                "general.architecture" => {
                    if !is_catalog_gguf_architecture(&value) {
                        return Err(CoreError::new(
                            ErrorCode::Unsupported,
                            format!(
                                "GGUF model {value} is not a supported word-timestamp ASR model"
                            ),
                        ));
                    }
                    architecture = Some(value);
                }
                "stt.variant" => {
                    if !is_catalog_gguf_variant(&value) {
                        return Err(CoreError::new(
                            ErrorCode::Unsupported,
                            format!(
                                "GGUF model variant {value} is not a supported word-timestamp ASR model"
                            ),
                        ));
                    }
                    variant = Some(value);
                }
                _ => license = Some(value),
            }
            if let (Some(arch), Some(var)) = (architecture.as_deref(), variant.as_deref())
                && !has_catalog_gguf(arch, var)
            {
                return Err(CoreError::new(
                    ErrorCode::Unsupported,
                    format!("GGUF model {arch}/{var} is not a supported word-timestamp ASR model"),
                ));
            }
        } else if skip_gguf_value(&mut reader, kind, 0)? == SkipOutcome::BudgetReached {
            budget_reached = true;
            break;
        }
        if architecture.is_some() && variant.is_some() && license.is_some() {
            break;
        }
    }
    match (architecture, variant) {
        (Some(architecture), Some(variant)) => Ok(GgufHeader {
            architecture,
            variant,
            license,
        }),
        _ if budget_reached => Err(invalid("GGUF metadata exceeds the scan limit")),
        (None, _) => Err(invalid("no general.architecture")),
        (_, None) => Err(invalid("no stt.variant")),
    }
}

fn skip_gguf_value(
    reader: &mut GgufReader,
    kind: u32,
    depth: u8,
) -> Result<SkipOutcome, CoreError> {
    let size = match kind {
        0 | 1 | 7 => 1,
        2 | 3 => 2,
        4..=6 => 4,
        10..=12 => 8,
        8 => {
            let Some(length) = reader.read_u64_within_budget()? else {
                return Ok(SkipOutcome::BudgetReached);
            };
            return reader.skip_bytes(length);
        }
        9 if depth == 0 => {
            let Some(element) = reader.read_u32_within_budget()? else {
                return Ok(SkipOutcome::BudgetReached);
            };
            let Some(count) = reader.read_u64_within_budget()? else {
                return Ok(SkipOutcome::BudgetReached);
            };
            if count > GGUF_MAX_ARRAY_ELEMENTS {
                return Err(CoreError::validation("GGUF array is too large"));
            }
            let fixed = match element {
                0 | 1 | 7 => Some(1_u64),
                2 | 3 => Some(2),
                4..=6 => Some(4),
                10..=12 => Some(8),
                _ => None,
            };
            if let Some(width) = fixed {
                let bytes = width
                    .checked_mul(count)
                    .ok_or_else(|| CoreError::validation("GGUF array is too large"))?;
                return reader.skip_bytes(bytes);
            }
            if element == 8 {
                for _ in 0..count {
                    if reader.pos >= GGUF_MAX_SCAN_BYTES {
                        return Ok(SkipOutcome::BudgetReached);
                    }
                    let Some(length) = reader.read_u64_within_budget()? else {
                        return Ok(SkipOutcome::BudgetReached);
                    };
                    if reader.skip_bytes(length)? == SkipOutcome::BudgetReached {
                        return Ok(SkipOutcome::BudgetReached);
                    }
                }
                return Ok(SkipOutcome::Skipped);
            }
            for _ in 0..count {
                if reader.pos >= GGUF_MAX_SCAN_BYTES {
                    return Ok(SkipOutcome::BudgetReached);
                }
                if skip_gguf_value(reader, element, depth + 1)? == SkipOutcome::BudgetReached {
                    return Ok(SkipOutcome::BudgetReached);
                }
            }
            return Ok(SkipOutcome::Skipped);
        }
        _ => return Err(CoreError::validation("Unsupported GGUF metadata type")),
    };
    reader.skip_bytes(size)
}

/// The model the pipeline will use for one role.
#[derive(Clone, Debug, Serialize)]
pub struct Resolution {
    pub role: ModelRole,
    pub model: Option<LocalModel>,
    /// "selected", "discovered", or "missing".
    pub source: &'static str,
    /// Catalog models that one consented download would provision.
    pub downloads: Vec<CatalogModel>,
}

fn allowed(role: ModelRole, candidates: &Option<Vec<&'static str>>, model_id: &str) -> bool {
    catalog_model(model_id).is_some_and(|model| model.role == role)
        && candidates
            .as_ref()
            .is_none_or(|ids| ids.contains(&model_id))
}

/// Resolve a model for `role` without writing to the registry. A still-valid
/// saved selection wins when allowed by `requested`; otherwise the best
/// discovered model is returned.
pub fn resolve(
    config: &ModelConfig,
    role: ModelRole,
    requested: Option<&str>,
) -> Result<Resolution, CoreError> {
    let registry = config.load_registry();
    resolve_with_discovery(config, &registry, role, requested, None)
}

fn resolve_with_discovery(
    config: &ModelConfig,
    registry: &Registry,
    role: ModelRole,
    requested: Option<&str>,
    precomputed: Option<&Discovery>,
) -> Result<Resolution, CoreError> {
    let candidates = match role {
        ModelRole::Asr => asr_candidates(requested)?,
        ModelRole::AudioClasses => None,
    };
    if let Some(selection) = registry.selection(role)
        && allowed(role, &candidates, &selection.model_id)
        && let Ok(model) = revalidate(selection)
        && model.model_id == selection.model_id
    {
        return Ok(Resolution {
            role,
            model: Some(model),
            source: "selected",
            downloads: Vec::new(),
        });
    }
    let owned_discovery;
    let discovery = match precomputed {
        Some(discovery) => discovery,
        None => {
            owned_discovery =
                discover_roots(&config.roots_with_registry(registry), MAX_SCAN_ENTRIES);
            &owned_discovery
        }
    };
    let order: Vec<&str> = match role {
        ModelRole::Asr => ASR_PREFERENCE.to_vec(),
        ModelRole::AudioClasses => vec!["yamnet-1"],
    };
    let found = order
        .iter()
        .filter(|id| allowed(role, &candidates, id))
        .find_map(|id| discovery.models.iter().find(|model| model.model_id == *id))
        .cloned();
    if let Some(model) = found {
        return Ok(Resolution {
            role,
            model: Some(model),
            source: "discovered",
            downloads: Vec::new(),
        });
    }
    let download = order
        .iter()
        .filter(|id| allowed(role, &candidates, id))
        .filter_map(|id| catalog_model(id))
        .find(|model| model.downloadable)
        .copied();
    Ok(Resolution {
        role,
        model: None,
        source: "missing",
        downloads: download.into_iter().collect(),
    })
}

/// Cheap check of a saved selection: same size and timestamp keeps the
/// earlier validation. A changed file is validated again.
fn revalidate(selection: &Selection) -> Result<LocalModel, CoreError> {
    let model = validate_path(&selection.path)?;
    if model.bytes != selection.bytes && model.role == ModelRole::Asr {
        return Err(CoreError::validation("The selected model changed size"));
    }
    Ok(model)
}

/// Validate and persist an explicit user selection.
pub fn select(config: &ModelConfig, role: ModelRole, path: &Path) -> Result<LocalModel, CoreError> {
    let model = validate_path(path)?;
    if model.role != role {
        return Err(CoreError::validation(format!(
            "{} is a {} model, not {}",
            model.path.display(),
            model.role.as_str(),
            role.as_str()
        )));
    }
    config.update_registry(|registry| {
        registry.select(role, Some(model.selection()));
        Ok(())
    })?;
    Ok(model)
}

/// Add a user model folder to the bounded root list.
pub fn add_root(config: &ModelConfig, path: &Path) -> Result<PathBuf, CoreError> {
    let path = fs::canonicalize(path).map_err(|error| {
        CoreError::new(
            ErrorCode::NotFound,
            format!("Model folder not found: {}: {error}", path.display()),
        )
    })?;
    if !path.is_dir() {
        return Err(CoreError::validation("A model root must be a folder"));
    }
    config.update_registry(|registry| {
        registry.format_version = 1;
        if !registry.roots.contains(&path) {
            if registry.roots.len() >= 16 {
                return Err(CoreError::validation(
                    "At most 16 user model folders are supported",
                ));
            }
            registry.roots.push(path.clone());
        }
        Ok(())
    })?;
    Ok(path)
}

/// Complete model report for hosts: roots, catalog, discovered, selection.
pub fn report(config: &ModelConfig) -> Result<Value, CoreError> {
    let registry = config.load_registry();
    let roots = config.roots_with_registry(&registry);
    let discovery = discover_roots(&roots, MAX_SCAN_ENTRIES);
    let asr = resolve_with_discovery(config, &registry, ModelRole::Asr, None, Some(&discovery))?;
    let audio = resolve_with_discovery(
        config,
        &registry,
        ModelRole::AudioClasses,
        None,
        Some(&discovery),
    )?;
    Ok(json!({
        "store_dir": config.store_dir(),
        "roots": roots.iter().map(|root| json!({
            "path": root.path, "source": root.source, "exists": root.path.is_dir()
        })).collect::<Vec<_>>(),
        "catalog": CATALOG,
        "discovered": discovery.models,
        "rejected": discovery.rejected,
        "truncated_roots": discovery.truncated_roots,
        "selected": {"asr": asr.model, "audio_classes": audio.model},
        "notes": [
            "Discovery reads only these roots with fixed depth and entry limits.",
            "Weights download only after an explicit allow_model_download consent.",
        ],
    }))
}

/// Progress callback: bytes written so far.
pub type DownloadProgress<'a> = &'a mut dyn FnMut(u64);

/// Download one catalog model into the store after explicit consent.
/// The file lands under a unique temporary name under a per-model lock, is
/// verified, then renamed into place.
pub fn provision(
    config: &ModelConfig,
    helpers: &HelperConfig,
    model: &CatalogModel,
    stopped: &dyn Fn() -> bool,
    progress: DownloadProgress<'_>,
) -> Result<LocalModel, CoreError> {
    if !model.downloadable {
        return Err(CoreError::new(
            ErrorCode::Unsupported,
            format!("{} is not offered for download", model.id),
        ));
    }
    let store = config.store_dir().ok_or_else(|| {
        CoreError::new(
            ErrorCode::Unsupported,
            "This engine has no model store directory",
        )
    })?;
    let target_dir = store.join(model.id);
    fs::create_dir_all(&target_dir)?;
    let target_dir = fs::canonicalize(&target_dir)?;
    let final_path = target_dir.join(model.filename);
    if let Ok(existing) = validate_path(&final_path)
        && existing.model_id == model.id
    {
        return Ok(existing);
    }
    // Keep this lock file in place. Removing it could detach an active lock
    // from the path used by another application process.
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(target_dir.join(".provision.lock"))?;
    match lock_file.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => {
            return Err(CoreError::new(
                ErrorCode::Conflict,
                format!(
                    "Another CliptIt process is downloading {}. Wait for it to finish.",
                    model.id
                ),
            ));
        }
        Err(fs::TryLockError::Error(error)) => return Err(error.into()),
    }
    let _provision_lock = FileLockGuard(lock_file);
    if let Ok(existing) = validate_path(&final_path)
        && existing.model_id == model.id
    {
        return Ok(existing);
    }
    ensure_free_space(&target_dir, model.bytes)?;
    if stopped() {
        return Err(CoreError::new(
            ErrorCode::JobFailed,
            "Model download cancelled",
        ));
    }
    let token = crate::model::random_id()?;
    let partial = target_dir.join(format!(
        ".{}.{}.{}.part",
        model.filename,
        std::process::id(),
        token
    ));
    let _partial_guard = TempFileGuard(partial.clone());
    download(helpers, model, &partial, stopped, progress)?;
    let partial_meta = fs::metadata(&partial)?;
    if !partial_meta.is_file() {
        return Err(CoreError::validation(format!(
            "Downloaded {} is not a regular file",
            model.id
        )));
    }
    let bytes = partial_meta.len();
    if model.bytes_exact {
        if bytes != model.bytes {
            return Err(CoreError::validation(format!(
                "Downloaded {} has {bytes} bytes, expected {}",
                model.id, model.bytes
            )));
        }
    } else if bytes == 0 || bytes > model.bytes.saturating_mul(2) {
        return Err(CoreError::validation(format!(
            "Downloaded {} has an unexpected size ({bytes} bytes)",
            model.id
        )));
    }
    let digest = sha256_file(&partial, stopped)?;
    if let Some(expected) = model.sha256
        && digest != expected
    {
        return Err(CoreError::validation(format!(
            "Downloaded {} failed SHA-256 verification",
            model.id
        )));
    }
    match model.format {
        ModelFormat::Gguf => {
            let validated = validate_path(&partial)?;
            if validated.model_id != model.id {
                return Err(CoreError::validation(format!(
                    "Downloaded {} validated as {}, not {}",
                    model.id, validated.model_id, model.id
                )));
            }
            fs::rename(&partial, &final_path)?;
            let metadata = fs::metadata(&final_path)?;
            let modified_ns = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |time| time.as_nanos().min(u128::from(u64::MAX)) as u64);
            let mut marker = final_path.as_os_str().to_owned();
            marker.push(".verified.json");
            atomic_json(
                Path::new(&marker),
                &json!({"bytes":metadata.len(),"sha256":digest,"modified_ns":modified_ns}),
            )?;
        }
        ModelFormat::SavedModel => {
            extract_saved_model(helpers, &partial, &final_path, model, &digest, stopped)?;
        }
    }
    drop(_partial_guard);
    let local = validate_path(&final_path)?;
    config.update_registry(|registry| {
        if registry.selection(model.role).is_none() {
            registry.select(model.role, Some(local.selection()));
        }
        Ok(())
    })?;
    Ok(local)
}

fn download(
    helpers: &HelperConfig,
    model: &CatalogModel,
    output: &Path,
    stopped: &dyn Fn() -> bool,
    progress: DownloadProgress<'_>,
) -> Result<(), CoreError> {
    // HTTPS only, including redirects. No credentials, cookies, or uploads.
    let mut command = Command::new(if cfg!(windows) { "curl.exe" } else { "curl" });
    helpers.configure_search_path(&mut command)?;
    command
        .args([
            "--fail",
            "--location",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--silent",
            "--show-error",
            "--retry",
            "2",
            "--connect-timeout",
            "30",
            "--max-filesize",
        ])
        .arg((model.bytes.saturating_mul(2)).to_string())
        .arg("--output")
        .arg(output)
        .arg("--")
        .arg(model.url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().map_err(|error| {
        CoreError::new(
            ErrorCode::NotFound,
            format!("Cannot start curl for the model download: {error}"),
        )
    })?;
    let stderr = child.stderr.take().map(|mut reader| {
        thread::spawn(move || {
            let mut text = String::new();
            let _ = (&mut reader).take(16 * 1_024).read_to_string(&mut text);
            text
        })
    });
    let status = loop {
        if stopped() {
            crate::jobs::terminate_helper(&mut child);
            let _ = child.wait();
            return Err(CoreError::new(
                ErrorCode::JobFailed,
                "Model download cancelled",
            ));
        }
        progress(fs::metadata(output).map_or(0, |metadata| metadata.len()));
        match child.try_wait()? {
            Some(status) => break status,
            None => thread::sleep(Duration::from_millis(100)),
        }
    };
    let errors = stderr
        .and_then(|reader| reader.join().ok())
        .unwrap_or_default();
    if !status.success() {
        return Err(CoreError::new(
            ErrorCode::JobFailed,
            format!(
                "Model download failed ({status}): {}",
                errors.trim().chars().take(400).collect::<String>()
            ),
        ));
    }
    progress(fs::metadata(output).map_or(0, |metadata| metadata.len()));
    Ok(())
}

const YAMNET_MAX_ARCHIVE_ENTRIES: usize = 64;
const YAMNET_MAX_ARCHIVE_DEPTH: usize = 8;
const YAMNET_MAX_FILE_BYTES: u64 = 64 * 1_024 * 1_024;
const YAMNET_MAX_EXTRACTED_BYTES: u64 = 128 * 1_024 * 1_024;
const YAMNET_MAX_STREAM_BYTES: u64 = 132 * 1_024 * 1_024;
const YAMNET_MAX_PAX_BYTES: u64 = 64 * 1_024;

/// Extract a SavedModel archive into a unique staging directory with bounded
/// stream and path validation, verify the tree, then publish it into place.
fn extract_saved_model(
    helpers: &HelperConfig,
    archive: &Path,
    final_dir: &Path,
    model: &CatalogModel,
    digest: &str,
    stopped: &dyn Fn() -> bool,
) -> Result<(), CoreError> {
    let parent = final_dir.parent().expect("Model directory has a parent");
    let token = crate::model::random_id()?;
    let staging = parent.join(format!(
        ".{}.{}.{}.staging",
        model.id,
        std::process::id(),
        token
    ));
    fs::create_dir(&staging)?;
    let _staging_guard = TempDirGuard(staging.clone());
    extract_tar_gz(helpers, archive, &staging, stopped)?;
    let mut entry_count = 0_usize;
    let mut total_bytes = 0_u64;
    verify_extracted_tree(&staging, 0, &mut entry_count, &mut total_bytes)?;
    validate_yamnet(&staging, 0)?;
    atomic_json(
        &staging.join("cliptit-source.json"),
        &json!({"url": model.url, "archive_sha256": digest}),
    )?;
    if fs::symlink_metadata(final_dir).is_ok() {
        let backup = parent.join(format!(
            ".{}.{}.{}.old",
            model.id,
            std::process::id(),
            token
        ));
        fs::rename(final_dir, &backup)?;
        if let Err(error) = fs::rename(&staging, final_dir) {
            let _ = fs::rename(&backup, final_dir);
            return Err(error.into());
        }
        let _ = fs::remove_dir_all(&backup);
    } else {
        fs::rename(&staging, final_dir)?;
    }
    Ok(())
}

fn extract_tar_gz(
    helpers: &HelperConfig,
    archive: &Path,
    staging: &Path,
    stopped: &dyn Fn() -> bool,
) -> Result<(), CoreError> {
    let (archive_file, _) = open_regular_file(archive)?;
    #[cfg(not(windows))]
    let mut command = {
        let mut cmd = Command::new("gzip");
        cmd.arg("-d")
            .stdin(Stdio::from(archive_file))
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        cmd
    };
    #[cfg(windows)]
    let mut command = {
        drop(archive_file);
        let mut cmd = Command::new("tar.exe");
        let mut source = std::ffi::OsString::from("@");
        source.push(archive.as_os_str());
        cmd.args(["-cf", "-", "--format=pax"])
            .arg(source)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        cmd
    };
    helpers.configure_search_path(&mut command)?;
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().map_err(|error| {
        CoreError::new(
            ErrorCode::NotFound,
            format!("Cannot start archive decompressor for the model archive: {error}"),
        )
    })?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| CoreError::new(ErrorCode::Io, "Decompressor stdout was not captured"))?;
    let extract_result = extract_tar_stream(
        stdout,
        staging,
        stopped,
        YAMNET_MAX_ARCHIVE_ENTRIES,
        YAMNET_MAX_FILE_BYTES,
        YAMNET_MAX_EXTRACTED_BYTES,
        YAMNET_MAX_STREAM_BYTES,
    );
    if extract_result.is_err() {
        crate::jobs::terminate_helper(&mut child);
        let _ = child.wait();
        return extract_result;
    }
    let status = child.wait()?;
    if !status.success() {
        return Err(CoreError::new(
            ErrorCode::JobFailed,
            format!("Could not extract the YAMNet archive ({status})"),
        ));
    }
    Ok(())
}

struct BoundedStream<R> {
    inner: R,
    read: u64,
    limit: u64,
}

impl<R: Read> BoundedStream<R> {
    fn new(inner: R, limit: u64) -> Self {
        Self {
            inner,
            read: 0,
            limit,
        }
    }

    fn read_chunk(
        &mut self,
        buf: &mut [u8],
        stopped: &dyn Fn() -> bool,
    ) -> Result<usize, CoreError> {
        loop {
            if stopped() {
                return Err(CoreError::new(
                    ErrorCode::JobFailed,
                    "Model extraction cancelled",
                ));
            }
            match self.inner.read(buf) {
                Ok(0) => return Ok(0),
                Ok(count) => {
                    self.read = self.read.saturating_add(count as u64);
                    if self.read > self.limit {
                        return Err(CoreError::validation(
                            "The model archive exceeds the size limit",
                        ));
                    }
                    return Ok(count);
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn read_block(
        &mut self,
        block: &mut [u8; 512],
        stopped: &dyn Fn() -> bool,
    ) -> Result<bool, CoreError> {
        let mut filled = 0_usize;
        while filled < block.len() {
            let count = self.read_chunk(&mut block[filled..], stopped)?;
            if count == 0 {
                if filled == 0 {
                    return Ok(false);
                }
                return Err(CoreError::validation("Truncated model archive"));
            }
            filled += count;
        }
        Ok(true)
    }

    fn read_exact_vec(
        &mut self,
        size: u64,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Vec<u8>, CoreError> {
        let mut out = vec![0_u8; size as usize];
        let mut filled = 0_usize;
        while filled < out.len() {
            let count = self.read_chunk(&mut out[filled..], stopped)?;
            if count == 0 {
                return Err(CoreError::validation("Truncated model archive"));
            }
            filled += count;
        }
        Ok(out)
    }

    fn skip_exact(
        &mut self,
        mut remaining: u64,
        stopped: &dyn Fn() -> bool,
    ) -> Result<(), CoreError> {
        let mut scratch = [0_u8; 4_096];
        while remaining > 0 {
            let take = (scratch.len() as u64).min(remaining) as usize;
            let count = self.read_chunk(&mut scratch[..take], stopped)?;
            if count == 0 {
                return Err(CoreError::validation("Truncated model archive"));
            }
            remaining -= count as u64;
        }
        Ok(())
    }

    fn drain_trailer(&mut self, stopped: &dyn Fn() -> bool) -> Result<(), CoreError> {
        let mut scratch = [0_u8; 4_096];
        while self.read_chunk(&mut scratch, stopped)? > 0 {}
        Ok(())
    }
}

fn extract_tar_stream<R: Read>(
    reader: R,
    staging: &Path,
    stopped: &dyn Fn() -> bool,
    max_entries: usize,
    max_file_bytes: u64,
    max_extracted_bytes: u64,
    max_stream_bytes: u64,
) -> Result<(), CoreError> {
    let mut stream = BoundedStream::new(reader, max_stream_bytes);
    let mut entries = 0_usize;
    let mut extracted_bytes = 0_u64;
    let mut pax_path: Option<String> = None;
    let mut pax_size: Option<u64> = None;
    let mut gnu_long_name: Option<String> = None;
    let mut header = [0_u8; 512];
    let mut copy_buf = vec![0_u8; 64 * 1_024];

    while stream.read_block(&mut header, stopped)? {
        if header.iter().all(|&byte| byte == 0) {
            stream.drain_trailer(stopped)?;
            break;
        }
        verify_tar_checksum(&header)?;
        let header_size = parse_tar_number(&header[124..136])?;
        let typeflag = header[156];
        let padding = |size: u64| -> u64 {
            let rem = size % 512;
            if rem == 0 { 0 } else { 512 - rem }
        };

        match typeflag {
            b'x' => {
                if header_size > YAMNET_MAX_PAX_BYTES {
                    return Err(CoreError::validation(
                        "The model archive metadata header is too large",
                    ));
                }
                let payload = stream.read_exact_vec(header_size, stopped)?;
                stream.skip_exact(padding(header_size), stopped)?;
                parse_pax_records(&payload, &mut pax_path, &mut pax_size)?;
                continue;
            }
            b'g' => {
                if header_size > YAMNET_MAX_PAX_BYTES {
                    return Err(CoreError::validation(
                        "The model archive metadata header is too large",
                    ));
                }
                stream.skip_exact(header_size, stopped)?;
                stream.skip_exact(padding(header_size), stopped)?;
                continue;
            }
            b'L' => {
                if header_size > 4_096 {
                    return Err(CoreError::validation(
                        "The model archive path header is too large",
                    ));
                }
                let payload = stream.read_exact_vec(header_size, stopped)?;
                stream.skip_exact(padding(header_size), stopped)?;
                let trimmed = payload.split(|&byte| byte == 0).next().unwrap_or(&[]);
                let name = std::str::from_utf8(trimmed)
                    .map_err(|_| CoreError::validation("Non-UTF-8 path in model archive"))?;
                gnu_long_name = Some(name.to_owned());
                continue;
            }
            b'1' | b'2' => {
                return Err(CoreError::validation("The model archive contains a link"));
            }
            b'0' | b'\0' | b'5' => {}
            _ => {
                return Err(CoreError::validation(
                    "The model archive contains an unsupported entry type",
                ));
            }
        }

        let is_dir = typeflag == b'5';
        let raw_path = pax_path
            .take()
            .or_else(|| gnu_long_name.take())
            .unwrap_or_else(|| tar_header_path(&header));
        let size = pax_size.take().unwrap_or(header_size);
        entries += 1;
        if entries > max_entries {
            return Err(CoreError::validation(
                "The model archive contains too many entries",
            ));
        }
        let rel = sanitize_archive_path(&raw_path, is_dir)?;
        if is_dir {
            if size != 0 {
                return Err(CoreError::validation(
                    "The model archive directory entry has unexpected data",
                ));
            }
            if let Some(rel) = rel {
                fs::create_dir_all(staging.join(rel))?;
            }
            continue;
        }
        if size > max_file_bytes {
            return Err(CoreError::validation(
                "The model archive contains an oversized file",
            ));
        }
        extracted_bytes = extracted_bytes
            .checked_add(size)
            .filter(|&total| total <= max_extracted_bytes)
            .ok_or_else(|| {
                CoreError::validation("The model archive exceeds the extracted size limit")
            })?;
        let rel = rel.ok_or_else(|| {
            CoreError::validation("The model archive contains an invalid file path")
        })?;
        let dest = staging.join(rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)
            .map_err(|error| {
                CoreError::validation(format!(
                    "Cannot create archive file {}: {error}",
                    dest.display()
                ))
            })?;
        let mut remaining = size;
        while remaining > 0 {
            let take = (copy_buf.len() as u64).min(remaining) as usize;
            let count = stream.read_chunk(&mut copy_buf[..take], stopped)?;
            if count == 0 {
                return Err(CoreError::validation("Truncated model archive"));
            }
            out.write_all(&copy_buf[..count])?;
            remaining -= count as u64;
        }
        stream.skip_exact(padding(size), stopped)?;
    }
    Ok(())
}

fn verify_tar_checksum(header: &[u8; 512]) -> Result<(), CoreError> {
    let expected = parse_tar_number(&header[148..156])?;
    let mut unsigned_sum = 0_u64;
    let mut signed_sum = 0_i64;
    for (index, &byte) in header.iter().enumerate() {
        let value = if (148..156).contains(&index) {
            b' '
        } else {
            byte
        };
        unsigned_sum += u64::from(value);
        signed_sum += i64::from(value as i8);
    }
    if unsigned_sum == expected || signed_sum == expected as i64 {
        Ok(())
    } else {
        Err(CoreError::validation("Invalid tar header checksum"))
    }
}

fn parse_tar_number(field: &[u8]) -> Result<u64, CoreError> {
    if field.first().is_some_and(|&byte| byte & 0x80 != 0) {
        if field[0] == 0xff {
            return Err(CoreError::validation("Negative tar header field"));
        }
        let mut value = u64::from(field[0] & 0x7f);
        for &byte in &field[1..] {
            value = value
                .checked_mul(256)
                .and_then(|shifted| shifted.checked_add(u64::from(byte)))
                .ok_or_else(|| CoreError::validation("Tar header field overflow"))?;
        }
        return Ok(value);
    }
    let text = std::str::from_utf8(field)
        .map_err(|_| CoreError::validation("Invalid tar numeric field"))?;
    let trimmed = text.trim_matches(|ch: char| ch == '\0' || ch == ' ');
    if trimmed.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(trimmed, 8).map_err(|_| CoreError::validation("Invalid tar octal field"))
}

fn tar_header_path(header: &[u8; 512]) -> String {
    let read_cstr = |slice: &[u8]| -> String {
        let end = slice
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(slice.len());
        String::from_utf8_lossy(&slice[..end]).into_owned()
    };
    let name = read_cstr(&header[0..100]);
    if &header[257..263] == b"ustar\0" {
        let prefix = read_cstr(&header[345..500]);
        if !prefix.is_empty() {
            return format!("{prefix}/{name}");
        }
    }
    name
}

fn parse_pax_records(
    payload: &[u8],
    pax_path: &mut Option<String>,
    pax_size: &mut Option<u64>,
) -> Result<(), CoreError> {
    let mut cursor = payload;
    while !cursor.is_empty() {
        let Some(space) = cursor.iter().position(|&byte| byte == b' ') else {
            return Err(CoreError::validation("Invalid PAX header in model archive"));
        };
        let len_str = std::str::from_utf8(&cursor[..space])
            .map_err(|_| CoreError::validation("Invalid PAX length in model archive"))?;
        let record_len: usize = len_str
            .parse()
            .map_err(|_| CoreError::validation("Invalid PAX length in model archive"))?;
        if record_len <= space + 1 || record_len > cursor.len() {
            return Err(CoreError::validation(
                "Truncated PAX record in model archive",
            ));
        }
        let record = &cursor[space + 1..record_len];
        cursor = &cursor[record_len..];
        let record = record
            .strip_suffix(b"\n")
            .ok_or_else(|| CoreError::validation("Unterminated PAX record in model archive"))?;
        if let Some(eq) = record.iter().position(|&byte| byte == b'=') {
            let key = &record[..eq];
            let value = &record[eq + 1..];
            if key == b"path" {
                *pax_path = Some(
                    std::str::from_utf8(value)
                        .map_err(|_| CoreError::validation("Non-UTF-8 PAX path in model archive"))?
                        .to_owned(),
                );
            } else if key == b"size" {
                let size_str = std::str::from_utf8(value)
                    .map_err(|_| CoreError::validation("Invalid PAX size in model archive"))?;
                *pax_size = Some(
                    size_str
                        .parse::<u64>()
                        .map_err(|_| CoreError::validation("Invalid PAX size in model archive"))?,
                );
            }
        }
    }
    Ok(())
}

fn sanitize_archive_path(raw: &str, is_dir: bool) -> Result<Option<PathBuf>, CoreError> {
    if raw
        .bytes()
        .any(|byte| byte == 0 || byte < 0x20 || byte == b'\\')
    {
        return Err(CoreError::validation(
            "The model archive contains an unsafe path",
        ));
    }
    if raw.starts_with('/') {
        return Err(CoreError::validation(
            "The model archive contains an absolute path",
        ));
    }
    let mut clean = PathBuf::new();
    let mut depth = 0_usize;
    for part in raw.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." || part.contains(':') {
            return Err(CoreError::validation(
                "The model archive contains an unsafe path",
            ));
        }
        depth += 1;
        if depth > YAMNET_MAX_ARCHIVE_DEPTH {
            return Err(CoreError::validation("The model archive is too deep"));
        }
        clean.push(part);
    }
    if clean.as_os_str().is_empty() {
        if is_dir {
            return Ok(None);
        }
        return Err(CoreError::validation(
            "The model archive contains an invalid file path",
        ));
    }
    Ok(Some(clean))
}

fn verify_extracted_tree(
    dir: &Path,
    depth: usize,
    entry_count: &mut usize,
    total_bytes: &mut u64,
) -> Result<(), CoreError> {
    if depth > YAMNET_MAX_ARCHIVE_DEPTH {
        return Err(CoreError::validation("The model archive is too deep"));
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        *entry_count += 1;
        if *entry_count > YAMNET_MAX_ARCHIVE_ENTRIES {
            return Err(CoreError::validation(
                "The model archive contains too many entries",
            ));
        }
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            return Err(CoreError::validation("The model archive contains a link"));
        }
        if kind.is_dir() {
            verify_extracted_tree(&entry.path(), depth + 1, entry_count, total_bytes)?;
        } else if kind.is_file() {
            let len = entry.metadata()?.len();
            if len > YAMNET_MAX_FILE_BYTES {
                return Err(CoreError::validation(
                    "The model archive contains an oversized file",
                ));
            }
            *total_bytes = total_bytes
                .checked_add(len)
                .filter(|&sum| sum <= YAMNET_MAX_EXTRACTED_BYTES)
                .ok_or_else(|| {
                    CoreError::validation("The model archive exceeds the extracted size limit")
                })?;
        } else {
            return Err(CoreError::validation(
                "The model archive contains an unsupported entry type",
            ));
        }
    }
    Ok(())
}

fn ensure_free_space(dir: &Path, bytes: u64) -> Result<(), CoreError> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(dir.as_os_str().as_bytes())
            .map_err(|_| CoreError::validation("Invalid model directory"))?;
        let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: `path` is a valid C string and `stats` is a valid out pointer.
        if unsafe { libc::statvfs(path.as_ptr(), &mut stats) } == 0 {
            let available = (stats.f_bavail as u64).saturating_mul(stats.f_frsize as u64);
            let needed = bytes.saturating_mul(2).saturating_add(512 * 1_024 * 1_024);
            if available < needed {
                return Err(CoreError::new(
                    ErrorCode::Io,
                    format!(
                        "Not enough free disk space for the model download: {} MiB free, {} MiB needed",
                        available / 1_048_576,
                        needed / 1_048_576
                    ),
                ));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (dir, bytes);
    Ok(())
}

/// SHA-256 of a file, as lowercase hex. Stops when `stopped` returns true.
pub fn sha256_file(path: &Path, stopped: &dyn Fn() -> bool) -> Result<String, CoreError> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 1 << 20];
    loop {
        if stopped() {
            return Err(CoreError::new(
                ErrorCode::JobFailed,
                "Verification cancelled",
            ));
        }
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(hasher.hex())
}

/// Small dependency-free SHA-256 (FIPS 180-4).
struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    filled: usize,
    length: u64,
}

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buffer: [0; 64],
            filled: 0,
            length: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.length = self.length.wrapping_add(data.len() as u64);
        while !data.is_empty() {
            let take = (64 - self.filled).min(data.len());
            self.buffer[self.filled..self.filled + take].copy_from_slice(&data[..take]);
            self.filled += take;
            data = &data[take..];
            if self.filled == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.filled = 0;
            }
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0_u32; 64];
        for (index, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[index] = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choice = (e & f) ^ (!e & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(choice)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(majority);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (state, value) in self.state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *state = state.wrapping_add(value);
        }
    }

    fn hex(mut self) -> String {
        let bits = self.length.wrapping_mul(8);
        self.update(&[0x80]);
        while self.filled != 56 {
            self.update(&[0]);
        }
        let mut block = self.buffer;
        block[56..].copy_from_slice(&bits.to_be_bytes());
        self.compress(&block);
        self.state
            .iter()
            .map(|word| format!("{word:08x}"))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::{
        Arc, Barrier,
        atomic::{AtomicBool, Ordering},
    };

    fn digest(data: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(data);
        hasher.hex()
    }

    #[test]
    fn sha256_matches_known_vectors() {
        assert_eq!(
            digest(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            digest(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let long = vec![b'a'; 1_000_000];
        assert_eq!(
            digest(&long),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    fn push_gguf_string(bytes: &mut Vec<u8>, text: &str) {
        bytes.extend((text.len() as u64).to_le_bytes());
        bytes.extend(text.as_bytes());
    }

    fn push_gguf_kv_string(bytes: &mut Vec<u8>, key: &str, value: &str) {
        push_gguf_string(bytes, key);
        bytes.extend(8_u32.to_le_bytes());
        push_gguf_string(bytes, value);
    }

    fn gguf(path: &Path, architecture: &str, variant: &str, pad_to: u64) {
        let mut bytes = b"GGUF".to_vec();
        bytes.extend(3_u32.to_le_bytes());
        bytes.extend(0_u64.to_le_bytes());
        bytes.extend(3_u64.to_le_bytes());
        push_gguf_kv_string(&mut bytes, "general.architecture", architecture);
        // A string array precedes the variant, like tokenizer metadata.
        push_gguf_string(&mut bytes, "general.languages");
        bytes.extend(9_u32.to_le_bytes());
        bytes.extend(8_u32.to_le_bytes());
        bytes.extend(2_u64.to_le_bytes());
        push_gguf_string(&mut bytes, "en");
        push_gguf_string(&mut bytes, "ja");
        push_gguf_kv_string(&mut bytes, "stt.variant", variant);
        let file = File::create(path).unwrap();
        std::io::Write::write_all(&mut &file, &bytes).unwrap();
        file.set_len(pad_to.max(bytes.len() as u64)).unwrap();
    }

    fn yamnet_class_map_csv() -> String {
        let mut classes = String::from("index,mid,display_name\n");
        for index in 0..521 {
            classes.push_str(&format!("{index},/m/{index},Class {index}\n"));
        }
        classes
    }

    fn write_valid_yamnet(dir: &Path) {
        fs::create_dir_all(dir.join("variables")).unwrap();
        fs::create_dir_all(dir.join("assets")).unwrap();
        fs::write(dir.join("saved_model.pb"), b"graph").unwrap();
        fs::write(dir.join("variables/variables.index"), b"index").unwrap();
        fs::write(
            dir.join("assets/yamnet_class_map.csv"),
            yamnet_class_map_csv(),
        )
        .unwrap();
    }

    fn push_tar_entry(archive: &mut Vec<u8>, path: &str, typeflag: u8, data: &[u8]) {
        let mut header = [0_u8; 512];
        let name_bytes = path.as_bytes();
        assert!(name_bytes.len() <= 100);
        header[..name_bytes.len()].copy_from_slice(name_bytes);
        header[100..108].copy_from_slice(b"0000644\0");
        header[108..116].copy_from_slice(b"0000000\0");
        header[116..124].copy_from_slice(b"0000000\0");
        let size_octal = format!("{:011o}\0", data.len());
        header[124..136].copy_from_slice(size_octal.as_bytes());
        header[136..148].copy_from_slice(b"00000000000\0");
        header[148..156].fill(b' ');
        header[156] = typeflag;
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
        let chksum = format!("{sum:06o}\0 ");
        header[148..156].copy_from_slice(chksum.as_bytes());
        archive.extend_from_slice(&header);
        archive.extend_from_slice(data);
        let rem = data.len() % 512;
        if rem != 0 {
            archive.resize(archive.len() + (512 - rem), 0);
        }
    }

    fn finish_tar(archive: &mut Vec<u8>) {
        archive.resize(archive.len() + 1024, 0);
    }

    fn build_valid_yamnet_tar() -> Vec<u8> {
        let mut tar = Vec::new();
        push_tar_entry(&mut tar, "./", b'5', &[]);
        push_tar_entry(&mut tar, "./saved_model.pb", b'0', b"graph");
        push_tar_entry(&mut tar, "./variables/", b'5', &[]);
        push_tar_entry(&mut tar, "./variables/variables.index", b'0', b"index");
        push_tar_entry(&mut tar, "./assets/", b'5', &[]);
        push_tar_entry(
            &mut tar,
            "./assets/yamnet_class_map.csv",
            b'0',
            yamnet_class_map_csv().as_bytes(),
        );
        finish_tar(&mut tar);
        tar
    }

    #[cfg(unix)]
    fn gzip_bytes(data: &[u8]) -> Vec<u8> {
        let mut child = Command::new("gzip")
            .arg("-c")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(data).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        output.stdout
    }

    #[cfg(unix)]
    fn write_script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cliptit-models-{name}-{}",
            crate::model::random_id().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn discovery_validates_metadata_and_keeps_resolve_read_only() {
        let app = temp_dir("app");
        let root = temp_dir("root");
        fs::create_dir_all(root.join("nested/deeper")).unwrap();
        // Sparse files keep the exact pinned sizes without using disk space.
        gguf(
            &root.join("nested/deeper/nano.gguf"),
            "cohere_v2",
            "cohere-transcribe-2.0-nano",
            527_797_280,
        );
        gguf(
            &root.join("parakeet.gguf"),
            "parakeet",
            "tdt-0.6b-v3",
            739_508_576,
        );
        gguf(
            &root.join("wrong-size.gguf"),
            "cohere_v2",
            "cohere-transcribe-2.0",
            10,
        );
        gguf(&root.join("vad.gguf"), "silero_vad", "v6", 10);
        fs::write(root.join("not-a-model.gguf"), b"nope").unwrap();
        let config = ModelConfig {
            app_dir: Some(app.clone()),
            extra_roots: vec![root.clone()],
            skip_shared_roots: true,
        };
        let found = discover(&config);
        let mut ids: Vec<_> = found
            .models
            .iter()
            .map(|model| model.model_id.as_str())
            .collect();
        ids.sort();
        assert_eq!(ids, ["cohere-transcribe-2.0-nano", "parakeet-tdt-0.6b-v3"]);
        assert_eq!(found.rejected.len(), 3);
        // Automatic resolution prefers Cohere 2 Nano without writing models.json.
        let auto = resolve(&config, ModelRole::Asr, None).unwrap();
        assert_eq!(auto.source, "discovered");
        assert_eq!(auto.model.unwrap().model_id, "cohere-transcribe-2.0-nano");
        assert!(!app.join("models.json").exists());
        assert_eq!(
            resolve(&config, ModelRole::Asr, None).unwrap().source,
            "discovered"
        );
        assert!(!app.join("models.json").exists());
        // Report discovers once and does not write models.json.
        TEST_DISCOVER_CALLS.with(|count| count.set(0));
        let summary = report(&config).unwrap();
        assert_eq!(TEST_DISCOVER_CALLS.with(|count| count.get()), 1);
        assert!(!app.join("models.json").exists());
        assert_eq!(
            summary["selected"]["asr"]["model_id"],
            "cohere-transcribe-2.0-nano"
        );
        // Explicitly selecting Cohere persists it; a one-off Parakeet lookup
        // must not overwrite the saved default.
        let chosen = select(
            &config,
            ModelRole::Asr,
            &root.join("nested/deeper/nano.gguf"),
        )
        .unwrap();
        assert_eq!(chosen.model_id, "cohere-transcribe-2.0-nano");
        assert_eq!(
            resolve(&config, ModelRole::Asr, None).unwrap().source,
            "selected"
        );
        let parakeet = resolve(&config, ModelRole::Asr, Some("parakeet-v3")).unwrap();
        assert_eq!(parakeet.source, "discovered");
        assert_eq!(parakeet.model.unwrap().family, "parakeet");
        let after_one_off = resolve(&config, ModelRole::Asr, None).unwrap();
        assert_eq!(after_one_off.source, "selected");
        assert_eq!(
            after_one_off.model.unwrap().model_id,
            "cohere-transcribe-2.0-nano"
        );
        // A missing family offers only its own pinned download.
        let cohere2 = resolve(&config, ModelRole::Asr, Some("cohere-transcribe-2.0")).unwrap();
        assert!(cohere2.model.is_none());
        assert_eq!(cohere2.downloads[0].id, "cohere-transcribe-2.0");
        assert_eq!(cohere2.downloads[0].bytes, 2_352_361_856);
        assert!(resolve(&config, ModelRole::Asr, Some("whisper")).is_err());
        // YAMNet is missing until a valid SavedModel is present.
        let yamnet = resolve(&config, ModelRole::AudioClasses, None).unwrap();
        assert_eq!(yamnet.downloads[0].license, "Apache-2.0");
        let saved = root.join("tfhub/abc");
        write_valid_yamnet(&saved);
        let yamnet = resolve(&config, ModelRole::AudioClasses, None).unwrap();
        assert_eq!(
            yamnet.model.unwrap().path,
            fs::canonicalize(&saved).unwrap()
        );
        // Explicit selection validates the role and updates the default.
        assert!(
            select(
                &config,
                ModelRole::AudioClasses,
                &root.join("parakeet.gguf")
            )
            .is_err()
        );
        let chosen = select(&config, ModelRole::Asr, &root.join("parakeet.gguf")).unwrap();
        assert_eq!(chosen.model_id, "parakeet-tdt-0.6b-v3");
        assert_eq!(
            resolve(&config, ModelRole::Asr, None)
                .unwrap()
                .model
                .unwrap()
                .model_id,
            "parakeet-tdt-0.6b-v3"
        );
        let _ = fs::remove_dir_all(app);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn gguf_scanner_handles_large_vocab_absent_license_budget_and_fast_noncatalog_reject() {
        let dir = temp_dir("gguf-scan");

        // 1. Large vocabulary (120,000 tokens) before stt.variant, no general.license.
        let large_vocab = dir.join("large-vocab.gguf");
        {
            let mut file = std::io::BufWriter::new(File::create(&large_vocab).unwrap());
            let mut header = b"GGUF".to_vec();
            header.extend(3_u32.to_le_bytes());
            header.extend(0_u64.to_le_bytes());
            header.extend(3_u64.to_le_bytes());
            push_gguf_kv_string(&mut header, "general.architecture", "cohere_v2");
            push_gguf_string(&mut header, "tokenizer.ggml.tokens");
            header.extend(9_u32.to_le_bytes());
            header.extend(8_u32.to_le_bytes());
            let token_count = 120_000_u64;
            header.extend(token_count.to_le_bytes());
            file.write_all(&header).unwrap();
            for index in 0..token_count {
                let token = format!("tok_{index:06}");
                file.write_all(&(token.len() as u64).to_le_bytes()).unwrap();
                file.write_all(token.as_bytes()).unwrap();
            }
            let mut tail = Vec::new();
            push_gguf_kv_string(&mut tail, "stt.variant", "cohere-transcribe-2.0-nano");
            file.write_all(&tail).unwrap();
            let inner = file.into_inner().unwrap();
            inner.set_len(527_797_280).unwrap();
        }
        let validated = validate_path(&large_vocab).unwrap();
        assert_eq!(validated.model_id, "cohere-transcribe-2.0-nano");
        assert_eq!(validated.license, "Apache-2.0");

        // 2. Required architecture and variant already read, optional license
        // absent, followed by metadata exceeding the 32 MiB scan budget.
        let past_budget = dir.join("past-budget.gguf");
        {
            let mut bytes = b"GGUF".to_vec();
            bytes.extend(3_u32.to_le_bytes());
            bytes.extend(0_u64.to_le_bytes());
            bytes.extend(3_u64.to_le_bytes());
            push_gguf_kv_string(&mut bytes, "general.architecture", "cohere_v2");
            push_gguf_kv_string(&mut bytes, "stt.variant", "cohere-transcribe-2.0-nano");
            // Fixed-width f32 array of 10,000,000 elements = 40 MiB (> 32 MiB budget).
            push_gguf_string(&mut bytes, "tokenizer.ggml.scores");
            bytes.extend(9_u32.to_le_bytes());
            bytes.extend(6_u32.to_le_bytes());
            bytes.extend(10_000_000_u64.to_le_bytes());
            let file = File::create(&past_budget).unwrap();
            (&file).write_all(&bytes).unwrap();
            file.set_len(527_797_280).unwrap();
        }
        let validated = validate_path(&past_budget).unwrap();
        assert_eq!(validated.model_id, "cohere-transcribe-2.0-nano");
        assert_eq!(validated.license, "Apache-2.0");

        // 2b. String array exceeding the 32 MiB scan budget after required keys
        // are read and optional license is absent also succeeds with fallback.
        let past_budget_strings = dir.join("past-budget-strings.gguf");
        {
            use std::io::{Seek, SeekFrom};
            let mut file = File::create(&past_budget_strings).unwrap();
            let mut bytes = b"GGUF".to_vec();
            bytes.extend(3_u32.to_le_bytes());
            bytes.extend(0_u64.to_le_bytes());
            bytes.extend(3_u64.to_le_bytes());
            push_gguf_kv_string(&mut bytes, "general.architecture", "cohere_v2");
            push_gguf_kv_string(&mut bytes, "stt.variant", "cohere-transcribe-2.0-nano");
            // 60 strings of 600 KiB each (~36 MiB > 32 MiB budget), written sparsely.
            push_gguf_string(&mut bytes, "tokenizer.ggml.tokens");
            bytes.extend(9_u32.to_le_bytes());
            bytes.extend(8_u32.to_le_bytes());
            bytes.extend(60_u64.to_le_bytes());
            file.write_all(&bytes).unwrap();
            let elem_len = 600_000_u64;
            for _ in 0..60 {
                file.write_all(&elem_len.to_le_bytes()).unwrap();
                file.seek(SeekFrom::Current(elem_len as i64)).unwrap();
            }
            file.set_len(527_797_280).unwrap();
        }
        let validated = validate_path(&past_budget_strings).unwrap();
        assert_eq!(validated.model_id, "cohere-transcribe-2.0-nano");
        assert_eq!(validated.license, "Apache-2.0");

        // 3. Scan budget reached BEFORE required stt.variant is still rejected.
        let missing_before_budget = dir.join("missing-before-budget.gguf");
        {
            let mut bytes = b"GGUF".to_vec();
            bytes.extend(3_u32.to_le_bytes());
            bytes.extend(0_u64.to_le_bytes());
            bytes.extend(3_u64.to_le_bytes());
            push_gguf_kv_string(&mut bytes, "general.architecture", "cohere_v2");
            push_gguf_string(&mut bytes, "tokenizer.ggml.scores");
            bytes.extend(9_u32.to_le_bytes());
            bytes.extend(6_u32.to_le_bytes());
            bytes.extend(10_000_000_u64.to_le_bytes());
            let file = File::create(&missing_before_budget).unwrap();
            (&file).write_all(&bytes).unwrap();
            file.set_len(527_797_280).unwrap();
        }
        let error = validate_path(&missing_before_budget).unwrap_err();
        assert_eq!(error.code, ErrorCode::Validation);
        assert!(error.message.contains("scan limit"), "{error:?}");

        // 4. Non-catalog architecture rejects immediately without scanning
        // trailing invalid or oversized metadata.
        let noncatalog = dir.join("llama.gguf");
        {
            let mut bytes = b"GGUF".to_vec();
            bytes.extend(3_u32.to_le_bytes());
            bytes.extend(0_u64.to_le_bytes());
            bytes.extend(2_u64.to_le_bytes());
            push_gguf_kv_string(&mut bytes, "general.architecture", "llama");
            // Trailing corrupt/unsupported metadata type that must never be reached.
            push_gguf_string(&mut bytes, "corrupt.tail");
            bytes.extend(999_u32.to_le_bytes());
            let file = File::create(&noncatalog).unwrap();
            (&file).write_all(&bytes).unwrap();
            file.set_len(64 * 1_024 * 1_024).unwrap();
        }
        let error = validate_path(&noncatalog).unwrap_err();
        assert_eq!(error.code, ErrorCode::Unsupported);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn discovery_bounds_directory_entries_and_scans_saved_model_siblings() {
        let root = temp_dir("siblings-and-budget");
        // Invalid saved_model.pb at root must not hide sibling GGUF or subdirs.
        fs::write(root.join("saved_model.pb"), b"invalid").unwrap();
        gguf(
            &root.join("nano.gguf"),
            "cohere_v2",
            "cohere-transcribe-2.0-nano",
            527_797_280,
        );
        fs::create_dir_all(root.join("sub")).unwrap();
        gguf(
            &root.join("sub/parakeet.gguf"),
            "parakeet",
            "tdt-0.6b-v3",
            739_508_576,
        );
        // Valid YAMNet directory with a colocated sibling GGUF exposes both.
        let colocated = root.join("yamnet-and-gguf");
        write_valid_yamnet(&colocated);
        gguf(
            &colocated.join("cohere2.gguf"),
            "cohere_v2",
            "cohere-transcribe-2.0",
            2_352_361_856,
        );
        let config = ModelConfig {
            app_dir: None,
            extra_roots: vec![root.clone()],
            skip_shared_roots: true,
        };
        let found = discover(&config);
        let mut ids: Vec<_> = found
            .models
            .iter()
            .map(|model| model.model_id.as_str())
            .collect();
        ids.sort();
        assert_eq!(
            ids,
            [
                "cohere-transcribe-2.0",
                "cohere-transcribe-2.0-nano",
                "parakeet-tdt-0.6b-v3",
                "yamnet-1",
            ]
        );
        assert_eq!(found.rejected.len(), 1);

        // Directory with more entries than the scan budget marks truncated.
        let crowded = temp_dir("crowded");
        for index in 0..40 {
            fs::write(crowded.join(format!("file-{index:03}.txt")), b"x").unwrap();
        }
        let truncated = discover_roots(&[ModelRoot::new(crowded.clone(), "test")], 10);
        assert_eq!(truncated.truncated_roots, vec![crowded.clone()]);

        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(crowded);
    }

    #[cfg(unix)]
    #[test]
    fn validation_and_discovery_reject_fifo_without_blocking() {
        let app = temp_dir("fifo-app");
        let root = temp_dir("fifo-root");
        let fifo = root.join("pipe.gguf");
        let status = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(status.success());
        let fifo_link = root.join("link-to-pipe.gguf");
        std::os::unix::fs::symlink(&fifo, &fifo_link).unwrap();

        // YAMNet directory whose class map is a FIFO must also fail fast.
        let yamnet_dir = root.join("bad-yamnet");
        fs::create_dir_all(yamnet_dir.join("variables")).unwrap();
        fs::create_dir_all(yamnet_dir.join("assets")).unwrap();
        fs::write(yamnet_dir.join("saved_model.pb"), b"graph").unwrap();
        fs::write(yamnet_dir.join("variables/variables.index"), b"index").unwrap();
        let csv_fifo = yamnet_dir.join("assets/yamnet_class_map.csv");
        let status = Command::new("mkfifo").arg(&csv_fifo).status().unwrap();
        assert!(status.success());

        let config = ModelConfig {
            app_dir: Some(app.clone()),
            extra_roots: vec![root.clone()],
            skip_shared_roots: true,
        };
        assert_eq!(
            validate_path(&fifo).unwrap_err().code,
            ErrorCode::Validation
        );
        assert_eq!(
            validate_path(&fifo_link).unwrap_err().code,
            ErrorCode::Validation
        );
        assert_eq!(
            select(&config, ModelRole::Asr, &fifo).unwrap_err().code,
            ErrorCode::Validation
        );
        assert_eq!(
            validate_path(&yamnet_dir).unwrap_err().code,
            ErrorCode::Validation
        );
        let found = discover(&config);
        assert!(found.models.is_empty());
        assert_eq!(found.rejected.len(), 2);

        let _ = fs::remove_dir_all(app);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn concurrent_registry_updates_preserve_all_changes() {
        let app = temp_dir("concurrent-reg-app");
        let root = temp_dir("concurrent-reg-root");
        let nano = root.join("nano.gguf");
        gguf(
            &nano,
            "cohere_v2",
            "cohere-transcribe-2.0-nano",
            527_797_280,
        );
        let yamnet = root.join("yamnet");
        write_valid_yamnet(&yamnet);
        let extra_dirs: Vec<PathBuf> = (0..6)
            .map(|index| {
                let dir = root.join(format!("extra-{index}"));
                fs::create_dir_all(&dir).unwrap();
                dir
            })
            .collect();

        let config = ModelConfig {
            app_dir: Some(app.clone()),
            extra_roots: vec![root.clone()],
            skip_shared_roots: true,
        };
        let barrier = Arc::new(Barrier::new(extra_dirs.len() + 2));
        let mut handles = Vec::new();
        {
            let config = config.clone();
            let nano = nano.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier.wait();
                select(&config, ModelRole::Asr, &nano).unwrap();
            }));
        }
        {
            let config = config.clone();
            let yamnet = yamnet.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier.wait();
                select(&config, ModelRole::AudioClasses, &yamnet).unwrap();
            }));
        }
        for dir in &extra_dirs {
            let config = config.clone();
            let dir = dir.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier.wait();
                add_root(&config, &dir).unwrap();
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let registry = config.load_registry();
        assert_eq!(
            registry.asr.as_ref().map(|sel| sel.model_id.as_str()),
            Some("cohere-transcribe-2.0-nano")
        );
        assert_eq!(
            registry
                .audio_classes
                .as_ref()
                .map(|sel| sel.model_id.as_str()),
            Some("yamnet-1")
        );
        for dir in &extra_dirs {
            let canonical = fs::canonicalize(dir).unwrap();
            assert!(
                registry.roots.contains(&canonical),
                "missing root {}",
                canonical.display()
            );
        }

        let _ = fs::remove_dir_all(app);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn tar_binary_size_rejects_overflow_instead_of_wrapping() {
        let mut size = [0_u8; 12];
        size[0] = 0x80;
        size[3] = 1; // 2^64 does not fit in u64.
        assert!(parse_tar_number(&size).is_err());
        size[3] = 0;
        size[4..].fill(0xff);
        assert_eq!(parse_tar_number(&size).unwrap(), u64::MAX);
    }

    #[test]
    fn tar_stream_rejects_traversal_links_special_entries_and_limits() {
        let never_stop = || false;

        // 1. Valid archive extracts cleanly.
        let valid_dir = temp_dir("tar-valid");
        let valid_tar = build_valid_yamnet_tar();
        extract_tar_stream(
            Cursor::new(valid_tar),
            &valid_dir,
            &never_stop,
            YAMNET_MAX_ARCHIVE_ENTRIES,
            YAMNET_MAX_FILE_BYTES,
            YAMNET_MAX_EXTRACTED_BYTES,
            YAMNET_MAX_STREAM_BYTES,
        )
        .unwrap();
        validate_yamnet(&valid_dir, 0).unwrap();

        // 2. Path traversal is rejected before creating anything outside staging.
        let escape_dir = temp_dir("tar-escape");
        let mut traversal_tar = Vec::new();
        push_tar_entry(&mut traversal_tar, "../escaped.txt", b'0', b"bad");
        finish_tar(&mut traversal_tar);
        let error = extract_tar_stream(
            Cursor::new(traversal_tar),
            &escape_dir,
            &never_stop,
            64,
            1024,
            4096,
            8192,
        )
        .unwrap_err();
        assert!(error.message.contains("unsafe path"), "{error:?}");
        assert!(!escape_dir.parent().unwrap().join("escaped.txt").exists());

        // 3. Absolute path is rejected.
        let mut abs_tar = Vec::new();
        push_tar_entry(&mut abs_tar, "/tmp/abs.txt", b'0', b"bad");
        finish_tar(&mut abs_tar);
        assert!(
            extract_tar_stream(
                Cursor::new(abs_tar),
                &escape_dir,
                &never_stop,
                64,
                1024,
                4096,
                8192
            )
            .is_err()
        );

        // 4. Symlink, hardlink, and FIFO entries are rejected before disk touch.
        for typeflag in *b"126" {
            let mut bad_tar = Vec::new();
            push_tar_entry(&mut bad_tar, "bad-entry", typeflag, &[]);
            finish_tar(&mut bad_tar);
            assert!(
                extract_tar_stream(
                    Cursor::new(bad_tar),
                    &escape_dir,
                    &never_stop,
                    64,
                    1024,
                    4096,
                    8192
                )
                .is_err()
            );
            assert!(!escape_dir.join("bad-entry").exists());
        }

        // 5. Entry count limit is enforced.
        let mut many_tar = Vec::new();
        for index in 0..5 {
            push_tar_entry(&mut many_tar, &format!("f{index}.txt"), b'0', b"a");
        }
        finish_tar(&mut many_tar);
        let many_dir = temp_dir("tar-many");
        let error = extract_tar_stream(
            Cursor::new(many_tar),
            &many_dir,
            &never_stop,
            3,
            1024,
            4096,
            16_384,
        )
        .unwrap_err();
        assert!(error.message.contains("too many entries"), "{error:?}");

        // 6. Extracted byte limit is enforced.
        let mut big_tar = Vec::new();
        push_tar_entry(&mut big_tar, "big.bin", b'0', &[0_u8; 2048]);
        finish_tar(&mut big_tar);
        let big_dir = temp_dir("tar-big");
        let error = extract_tar_stream(
            Cursor::new(big_tar),
            &big_dir,
            &never_stop,
            64,
            1024,
            4096,
            16_384,
        )
        .unwrap_err();
        assert!(error.message.contains("oversized"), "{error:?}");

        let _ = fs::remove_dir_all(valid_dir);
        let _ = fs::remove_dir_all(escape_dir);
        let _ = fs::remove_dir_all(many_dir);
        let _ = fs::remove_dir_all(big_dir);
    }

    #[cfg(unix)]
    #[test]
    fn provision_isolates_temp_files_serializes_locks_and_preserves_existing_default() {
        let app = temp_dir("prov-app");
        let bin = temp_dir("prov-bin");
        let archive_path = temp_dir("prov-archive").join("yamnet.tar.gz");
        fs::write(&archive_path, gzip_bytes(&build_valid_yamnet_tar())).unwrap();

        let yamnet = catalog_model("yamnet-1").unwrap();
        let target_dir = app.join("models").join(yamnet.id);
        fs::create_dir_all(&target_dir).unwrap();

        // Pre-existing foreign staging files must never be deleted by our run.
        let foreign_part = target_dir.join(".yamnet-1.part");
        let foreign_staging = target_dir.join(".yamnet-staging");
        fs::write(&foreign_part, b"other-process-part").unwrap();
        fs::create_dir_all(&foreign_staging).unwrap();
        fs::write(foreign_staging.join("keep"), b"other").unwrap();

        let config = ModelConfig {
            app_dir: Some(app.clone()),
            extra_roots: Vec::new(),
            skip_shared_roots: true,
        };
        let helpers = HelperConfig {
            search_dirs: vec![bin.clone()],
            ..HelperConfig::default()
        };

        // 1. Failing download removes only its own temp file.
        write_script(
            &bin.join("curl"),
            "#!/bin/sh\n\
             out=''\n\
             while [ $# -gt 0 ]; do\n\
               if [ \"$1\" = '--output' ]; then out=\"$2\"; shift 2; continue; fi\n\
               shift\n\
             done\n\
             printf 'partial-data' > \"$out\"\n\
             exit 22\n",
        );
        let mut progress = |_| {};
        let err = provision(&config, &helpers, yamnet, &|| false, &mut progress).unwrap_err();
        assert_eq!(err.code, ErrorCode::JobFailed);
        assert!(foreign_part.exists());
        assert!(foreign_staging.join("keep").exists());
        let leftover_parts: Vec<_> = fs::read_dir(&target_dir)
            .unwrap()
            .flatten()
            .filter(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                name.ends_with(".part") && name != ".yamnet-1.part"
            })
            .collect();
        assert!(leftover_parts.is_empty(), "{leftover_parts:?}");

        // 2. Cancelled download cleans only its own temp file.
        write_script(
            &bin.join("curl"),
            "#!/bin/sh\n\
             out=''\n\
             while [ $# -gt 0 ]; do\n\
               if [ \"$1\" = '--output' ]; then out=\"$2\"; shift 2; continue; fi\n\
               shift\n\
             done\n\
             printf 'slow-data' > \"$out\"\n\
             sleep 5\n",
        );
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let trigger = thread::spawn(move || {
            thread::sleep(Duration::from_millis(120));
            cancel_bg.store(true, Ordering::Release);
        });
        let err = provision(
            &config,
            &helpers,
            yamnet,
            &|| cancel.load(Ordering::Acquire),
            &mut progress,
        )
        .unwrap_err();
        trigger.join().unwrap();
        assert!(err.message.contains("cancelled"), "{err:?}");
        assert!(foreign_part.exists());
        assert!(foreign_staging.join("keep").exists());
        let leftover_parts: Vec<_> = fs::read_dir(&target_dir)
            .unwrap()
            .flatten()
            .filter(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                name.ends_with(".part") && name != ".yamnet-1.part"
            })
            .collect();
        assert!(leftover_parts.is_empty(), "{leftover_parts:?}");

        // 3. Holding the per-model lock blocks concurrent provisioning with Conflict.
        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(target_dir.join(".provision.lock"))
            .unwrap();
        lock_file.try_lock().unwrap();
        let conflict = provision(&config, &helpers, yamnet, &|| false, &mut progress).unwrap_err();
        assert_eq!(conflict.code, ErrorCode::Conflict);
        assert!(foreign_part.exists());
        lock_file.unlock().unwrap();
        drop(lock_file);

        // 4. Successful download validates archive, publishes yamnet-1, and sets
        // default only because audio_classes was absent.
        write_script(
            &bin.join("curl"),
            &format!(
                "#!/bin/sh\n\
                 out=''\n\
                 while [ $# -gt 0 ]; do\n\
                   if [ \"$1\" = '--output' ]; then out=\"$2\"; shift 2; continue; fi\n\
                   shift\n\
                 done\n\
                 cp '{}' \"$out\"\n",
                archive_path.display()
            ),
        );
        let local = provision(&config, &helpers, yamnet, &|| false, &mut progress).unwrap();
        assert_eq!(local.model_id, "yamnet-1");
        assert!(foreign_part.exists());
        assert!(foreign_staging.join("keep").exists());
        assert_eq!(
            resolve(&config, ModelRole::AudioClasses, None)
                .unwrap()
                .source,
            "selected"
        );

        // 5. If an explicit default already exists, provisioning into a fresh
        // store does not overwrite that default.
        let existing_yamnet = temp_dir("existing-yamnet");
        write_valid_yamnet(&existing_yamnet);
        let explicit = select(&config, ModelRole::AudioClasses, &existing_yamnet).unwrap();
        fs::remove_dir_all(&local.path).unwrap();
        let provisioned = provision(&config, &helpers, yamnet, &|| false, &mut progress).unwrap();
        assert_eq!(provisioned.model_id, "yamnet-1");
        let resolved = resolve(&config, ModelRole::AudioClasses, None).unwrap();
        assert_eq!(resolved.source, "selected");
        assert_eq!(resolved.model.unwrap().path, explicit.path);

        // 6. Malicious tar.gz archive (path traversal) is rejected before publication
        // and leaves no staging directory behind.
        let bad_archive = archive_path.parent().unwrap().join("bad-yamnet.tar.gz");
        let mut bad_tar = Vec::new();
        push_tar_entry(&mut bad_tar, "../escape.txt", b'0', b"nope");
        finish_tar(&mut bad_tar);
        fs::write(&bad_archive, gzip_bytes(&bad_tar)).unwrap();
        fs::remove_dir_all(&provisioned.path).unwrap();
        write_script(
            &bin.join("curl"),
            &format!(
                "#!/bin/sh\n\
                 out=''\n\
                 while [ $# -gt 0 ]; do\n\
                   if [ \"$1\" = '--output' ]; then out=\"$2\"; shift 2; continue; fi\n\
                   shift\n\
                 done\n\
                 cp '{}' \"$out\"\n",
                bad_archive.display()
            ),
        );
        let bad_err = provision(&config, &helpers, yamnet, &|| false, &mut progress).unwrap_err();
        assert_eq!(bad_err.code, ErrorCode::Validation);
        assert!(!target_dir.join(yamnet.filename).exists());
        assert!(!target_dir.parent().unwrap().join("escape.txt").exists());
        assert!(foreign_part.exists());
        assert!(foreign_staging.join("keep").exists());

        let _ = fs::remove_dir_all(app);
        let _ = fs::remove_dir_all(bin);
        let _ = fs::remove_dir_all(archive_path.parent().unwrap());
        let _ = fs::remove_dir_all(existing_yamnet);
    }
}
