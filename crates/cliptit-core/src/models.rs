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
    fs::{self, File},
    io::{BufReader, Read, Seek, SeekFrom},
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

    fn save_registry(&self, registry: &Registry) -> Result<(), CoreError> {
        let path = self.registry_path().ok_or_else(|| {
            CoreError::new(
                ErrorCode::Unsupported,
                "This engine has no application data directory for model selection",
            )
        })?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        atomic_json(&path, registry)
    }

    /// Bounded known roots, in priority order, without duplicates.
    pub fn roots(&self) -> Vec<ModelRoot> {
        let mut roots = Vec::new();
        if let Some(store) = self.store_dir() {
            roots.push(ModelRoot::new(store, "cliptit"));
        }
        for root in &self.extra_roots {
            roots.push(ModelRoot::new(root.clone(), "environment"));
        }
        for root in self.load_registry().roots {
            roots.push(ModelRoot::new(root, "user"));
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
    if let Some(home) = &home {
        if cfg!(target_os = "macos") {
            roots.push((home.join("Library/Application Support/hex/models"), "hex"));
        }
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

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
struct Registry {
    format_version: u32,
    roots: Vec<PathBuf>,
    asr: Option<Selection>,
    audio_classes: Option<Selection>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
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

/// Scan all known roots with fixed depth and entry limits.
pub fn discover(config: &ModelConfig) -> Discovery {
    let mut discovery = Discovery::default();
    let mut seen = HashSet::new();
    for root in config.roots() {
        let mut budget = MAX_SCAN_ENTRIES;
        scan(&root.path, 0, &mut budget, &mut discovery, &mut seen);
        if budget == 0 {
            discovery.truncated_roots.push(root.path.clone());
        }
    }
    discovery
}

fn scan(
    dir: &Path,
    depth: usize,
    budget: &mut usize,
    discovery: &mut Discovery,
    seen: &mut HashSet<PathBuf>,
) {
    if depth > MAX_SCAN_DEPTH || *budget == 0 {
        return;
    }
    if dir.join("saved_model.pb").is_file() {
        consider(dir, discovery, seen);
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if *budget == 0 {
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
            scan(&path, depth + 1, budget, discovery, seen);
        } else if path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("gguf"))
        {
            // Hugging Face snapshots link files to blobs. Follow file links only.
            consider(&path, discovery, seen);
        }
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
    } else {
        validate_gguf(&path, &metadata)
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
    let Ok(value) = read_json(Path::new(&marker), 4_096) else {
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
    let graph_bytes = fs::metadata(&graph)
        .map_err(|_| invalid("saved_model.pb is missing"))?
        .len();
    if graph_bytes == 0 || graph_bytes > 64 * 1_024 * 1_024 {
        return Err(invalid("saved_model.pb has an unexpected size"));
    }
    let variables = dir.join("variables/variables.index");
    if !variables.is_file() {
        return Err(invalid("variables/variables.index is missing"));
    }
    let class_map = dir.join("assets/yamnet_class_map.csv");
    let mut text = String::new();
    File::open(&class_map)
        .map_err(|_| invalid("assets/yamnet_class_map.csv is missing"))?
        .take(128 * 1_024)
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
            bytes += entry.metadata().map_or(0, |metadata| metadata.len());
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

/// Read `general.architecture` and `stt.variant` from GGUF metadata.
/// Arrays are skipped. Reading stops at a fixed byte and entry limit.
fn read_gguf_header(path: &Path) -> Result<GgufHeader, CoreError> {
    let invalid = |reason: &str| CoreError::validation(format!("{}: {reason}", path.display()));
    let mut reader = BufReader::new(File::open(path)?);
    let mut magic = [0_u8; 4];
    reader
        .read_exact(&mut magic)
        .map_err(|_| invalid("file is too short for GGUF"))?;
    if &magic != b"GGUF" {
        return Err(invalid("missing GGUF magic"));
    }
    let version = read_u32(&mut reader)?;
    if !(2..=3).contains(&version) {
        return Err(invalid("unsupported GGUF version"));
    }
    let _tensors = read_u64(&mut reader)?;
    let kv_count = read_u64(&mut reader)?;
    if kv_count > GGUF_MAX_KV {
        return Err(invalid("too many GGUF metadata entries"));
    }
    let (mut architecture, mut variant, mut license) = (None, None, None);
    for _ in 0..kv_count {
        if reader.stream_position()? > GGUF_MAX_SCAN_BYTES {
            break;
        }
        let key = read_gguf_string(&mut reader)?;
        let kind = read_u32(&mut reader)?;
        let wanted = matches!(
            key.as_str(),
            "general.architecture" | "stt.variant" | "general.license"
        );
        if kind == 8 && wanted {
            let value = read_gguf_string(&mut reader)?;
            match key.as_str() {
                "general.architecture" => architecture = Some(value),
                "stt.variant" => variant = Some(value),
                _ => license = Some(value),
            }
        } else {
            skip_gguf_value(&mut reader, kind, 0)?;
        }
        if architecture.is_some() && variant.is_some() && license.is_some() {
            break;
        }
    }
    Ok(GgufHeader {
        architecture: architecture.ok_or_else(|| invalid("no general.architecture"))?,
        variant: variant.ok_or_else(|| invalid("no stt.variant"))?,
        license,
    })
}

fn read_u32(reader: &mut impl Read) -> Result<u32, CoreError> {
    let mut bytes = [0; 4];
    reader.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_u64(reader: &mut impl Read) -> Result<u64, CoreError> {
    let mut bytes = [0; 8];
    reader.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

fn read_gguf_string(reader: &mut impl Read) -> Result<String, CoreError> {
    let length = read_u64(reader)?;
    if length > GGUF_MAX_STRING {
        return Err(CoreError::validation("GGUF string exceeds 1 MiB"));
    }
    let mut bytes = vec![0; length as usize];
    reader.read_exact(&mut bytes)?;
    String::from_utf8(bytes).map_err(|_| CoreError::validation("GGUF string is not UTF-8"))
}

fn skip_gguf_value<R: Read + Seek>(reader: &mut R, kind: u32, depth: u8) -> Result<(), CoreError> {
    let size = match kind {
        0 | 1 | 7 => 1,
        2 | 3 => 2,
        4..=6 => 4,
        10..=12 => 8,
        8 => {
            let length = read_u64(reader)?;
            if length > GGUF_MAX_STRING {
                return Err(CoreError::validation("GGUF string exceeds 1 MiB"));
            }
            reader.seek(SeekFrom::Current(length as i64))?;
            return Ok(());
        }
        9 if depth == 0 => {
            let element = read_u32(reader)?;
            let count = read_u64(reader)?;
            if count > 16 * 1_024 * 1_024 {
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
                reader.seek(SeekFrom::Current((width * count) as i64))?;
            } else {
                for _ in 0..count {
                    skip_gguf_value(reader, element, depth + 1)?;
                    if reader.stream_position()? > GGUF_MAX_SCAN_BYTES {
                        return Err(CoreError::validation(
                            "GGUF metadata exceeds the scan limit",
                        ));
                    }
                }
            }
            return Ok(());
        }
        _ => return Err(CoreError::validation("Unsupported GGUF metadata type")),
    };
    reader.seek(SeekFrom::Current(size))?;
    Ok(())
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

/// Resolve a model for `role`. A still-valid saved selection wins. Otherwise
/// the best discovered model is selected and saved for later runs.
pub fn resolve(
    config: &ModelConfig,
    role: ModelRole,
    requested: Option<&str>,
) -> Result<Resolution, CoreError> {
    let candidates = match role {
        ModelRole::Asr => asr_candidates(requested)?,
        ModelRole::AudioClasses => None,
    };
    let mut registry = config.load_registry();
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
    let discovery = discover(config);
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
        registry.select(role, Some(model.selection()));
        // A read-only data directory still allows this run.
        let _ = config.save_registry(&registry);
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
    let mut registry = config.load_registry();
    registry.select(role, Some(model.selection()));
    config.save_registry(&registry)?;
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
    let mut registry = config.load_registry();
    registry.format_version = 1;
    if !registry.roots.contains(&path) {
        if registry.roots.len() >= 16 {
            return Err(CoreError::validation(
                "At most 16 user model folders are supported",
            ));
        }
        registry.roots.push(path.clone());
    }
    config.save_registry(&registry)?;
    Ok(path)
}

/// Complete model report for hosts: roots, catalog, discovered, selection.
pub fn report(config: &ModelConfig) -> Result<Value, CoreError> {
    let discovery = discover(config);
    let asr = resolve(config, ModelRole::Asr, None)?;
    let audio = resolve(config, ModelRole::AudioClasses, None)?;
    Ok(json!({
        "store_dir": config.store_dir(),
        "roots": config.roots().iter().map(|root| json!({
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
/// The file lands under a temporary name, is verified, then renamed.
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
    ensure_free_space(&target_dir, model.bytes)?;
    let partial = target_dir.join(format!(".{}.part", model.filename));
    let _ = fs::remove_file(&partial);
    let result = download(helpers, model, &partial, stopped, progress).and_then(|()| {
        let bytes = fs::metadata(&partial)?.len();
        if model.bytes_exact && bytes != model.bytes {
            return Err(CoreError::validation(format!(
                "Downloaded {} has {bytes} bytes, expected {}",
                model.id, model.bytes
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
                Ok(())
            }
            ModelFormat::SavedModel => extract_saved_model(helpers, &partial, &final_path, &digest),
        }
    });
    let _ = fs::remove_file(&partial);
    result?;
    let local = validate_path(&final_path)?;
    let mut registry = config.load_registry();
    if registry.selection(model.role).is_none() {
        registry.select(model.role, Some(local.selection()));
        config.save_registry(&registry)?;
    }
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

/// Extract a SavedModel archive into staging, refuse links, validate, then
/// rename the directory into place.
fn extract_saved_model(
    helpers: &HelperConfig,
    archive: &Path,
    final_dir: &Path,
    digest: &str,
) -> Result<(), CoreError> {
    let parent = final_dir.parent().expect("Model directory has a parent");
    let staging = parent.join(".yamnet-staging");
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging)?;
    let result = (|| {
        let mut command = Command::new("tar");
        helpers.configure_search_path(&mut command)?;
        let status = command
            .arg("-xzf")
            .arg(archive)
            .arg("-C")
            .arg(&staging)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if !status.success() {
            return Err(CoreError::new(
                ErrorCode::JobFailed,
                format!("Could not extract the YAMNet archive ({status})"),
            ));
        }
        refuse_links(&staging, 0)?;
        validate_yamnet(&staging, 0)?;
        atomic_json(
            &staging.join("cliptit-source.json"),
            &json!({"url": catalog_model("yamnet-1").map(|model| model.url), "archive_sha256": digest}),
        )?;
        if final_dir.exists() {
            fs::remove_dir_all(final_dir)?;
        }
        fs::rename(&staging, final_dir)?;
        Ok(())
    })();
    let _ = fs::remove_dir_all(&staging);
    result
}

fn refuse_links(dir: &Path, depth: usize) -> Result<(), CoreError> {
    if depth > 8 {
        return Err(CoreError::validation("The model archive is too deep"));
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            return Err(CoreError::validation("The model archive contains a link"));
        }
        if kind.is_dir() {
            refuse_links(&entry.path(), depth + 1)?;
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
        for (index, chunk) in block.chunks_exact(4).enumerate() {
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

    fn gguf(path: &Path, architecture: &str, variant: &str, pad_to: u64) {
        let mut bytes = b"GGUF".to_vec();
        bytes.extend(3_u32.to_le_bytes());
        bytes.extend(0_u64.to_le_bytes());
        bytes.extend(3_u64.to_le_bytes());
        let mut string = |bytes: &mut Vec<u8>, text: &str| {
            bytes.extend((text.len() as u64).to_le_bytes());
            bytes.extend(text.as_bytes());
        };
        string(&mut bytes, "general.architecture");
        bytes.extend(8_u32.to_le_bytes());
        string(&mut bytes, architecture);
        // A string array precedes the variant, like tokenizer metadata.
        string(&mut bytes, "general.languages");
        bytes.extend(9_u32.to_le_bytes());
        bytes.extend(8_u32.to_le_bytes());
        bytes.extend(2_u64.to_le_bytes());
        string(&mut bytes, "en");
        string(&mut bytes, "ja");
        string(&mut bytes, "stt.variant");
        bytes.extend(8_u32.to_le_bytes());
        string(&mut bytes, variant);
        let file = File::create(path).unwrap();
        std::io::Write::write_all(&mut &file, &bytes).unwrap();
        file.set_len(pad_to.max(bytes.len() as u64)).unwrap();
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
    fn discovery_validates_metadata_and_persists_family_aware_selection() {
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
        // Automatic choice prefers Cohere 2 Nano and saves it.
        let auto = resolve(&config, ModelRole::Asr, None).unwrap();
        assert_eq!(auto.source, "discovered");
        assert_eq!(auto.model.unwrap().model_id, "cohere-transcribe-2.0-nano");
        assert_eq!(
            resolve(&config, ModelRole::Asr, None).unwrap().source,
            "selected"
        );
        // A Parakeet request never resolves to the selected Cohere file.
        let parakeet = resolve(&config, ModelRole::Asr, Some("parakeet-v3")).unwrap();
        assert_eq!(parakeet.model.unwrap().family, "parakeet");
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
        fs::create_dir_all(saved.join("variables")).unwrap();
        fs::create_dir_all(saved.join("assets")).unwrap();
        fs::write(saved.join("saved_model.pb"), b"graph").unwrap();
        fs::write(saved.join("variables/variables.index"), b"index").unwrap();
        let mut classes = String::from("index,mid,display_name\n");
        for index in 0..521 {
            classes.push_str(&format!("{index},/m/{index},Class {index}\n"));
        }
        fs::write(saved.join("assets/yamnet_class_map.csv"), classes).unwrap();
        let yamnet = resolve(&config, ModelRole::AudioClasses, None).unwrap();
        assert_eq!(
            yamnet.model.unwrap().path,
            fs::canonicalize(&saved).unwrap()
        );
        // Explicit selection validates the role.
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
}
