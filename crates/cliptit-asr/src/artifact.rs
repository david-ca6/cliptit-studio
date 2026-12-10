use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::AsrError;

/// Version of the CliptIt helper artifact JSON envelope.
pub const HELPER_FORMAT_VERSION: u32 = 1;
/// Artifact kind value for transcript helper outputs.
pub const TRANSCRIPT_ARTIFACT_KIND: &str = "transcript";

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Versioned helper artifact envelope consumed by `cliptit-core`.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct HelperArtifact {
    pub format_version: u32,
    pub kind: String,
    pub source_id: String,
    pub data: TranscriptArtifactData,
}

/// Payload inside `HelperArtifact::data` for `kind == "transcript"`.
/// Matches `cliptit-core/src/jobs.rs::TranscriptData` (`spans` + `provenance`).
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct TranscriptArtifactData {
    #[serde(alias = "transcript")]
    pub spans: Vec<TranscriptSpan>,
    pub provenance: Provenance,
}

/// Transcript span matching `cliptit_core::TranscriptSpan`.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct TranscriptSpan {
    pub id: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
    #[serde(default)]
    pub words: Vec<TranscriptWord>,
}

/// Word timestamp matching `cliptit_core::Word`.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct TranscriptWord {
    pub text: String,
    pub start_ms: u64,
    pub end_ms: u64,
}

/// Provenance record matching `cliptit_core::Provenance`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Provenance {
    #[serde(default)]
    pub model_id: String,
    #[serde(default)]
    pub revision: Option<String>,
    #[serde(default)]
    pub runtime: String,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub timestamp_granularity: String,
    #[serde(default)]
    pub generation_parameters: serde_json::Value,
}

/// Validates that `artifact` satisfies the helper contract and `cliptit-core::Project::validate`
/// transcript invariants against `source_duration_ms`.
pub fn validate_artifact(
    artifact: &HelperArtifact,
    source_duration_ms: u64,
) -> Result<(), AsrError> {
    if artifact.format_version != HELPER_FORMAT_VERSION {
        return Err(AsrError::ArtifactValidation(format!(
            "unsupported format_version {}; expected {}",
            artifact.format_version, HELPER_FORMAT_VERSION
        )));
    }
    if artifact.kind != TRANSCRIPT_ARTIFACT_KIND {
        return Err(AsrError::ArtifactValidation(format!(
            "unexpected artifact kind '{}'; expected '{}'",
            artifact.kind, TRANSCRIPT_ARTIFACT_KIND
        )));
    }
    if artifact.source_id.trim().is_empty() {
        return Err(AsrError::ArtifactValidation(
            "source_id must not be empty".to_owned(),
        ));
    }
    if artifact.data.provenance.model_id.trim().is_empty() {
        return Err(AsrError::ArtifactValidation(
            "provenance.model_id must not be empty".to_owned(),
        ));
    }
    if artifact.data.provenance.runtime.trim().is_empty() {
        return Err(AsrError::ArtifactValidation(
            "provenance.runtime must not be empty".to_owned(),
        ));
    }
    if artifact.data.provenance.timestamp_granularity != "word" {
        return Err(AsrError::ArtifactValidation(format!(
            "provenance.timestamp_granularity must be 'word', got '{}'",
            artifact.data.provenance.timestamp_granularity
        )));
    }

    let mut ids = HashSet::new();
    let mut previous_start = 0_u64;
    for span in &artifact.data.spans {
        if span.id.is_empty() || !ids.insert(span.id.as_str()) {
            return Err(AsrError::ArtifactValidation(format!(
                "transcript span IDs must be non-empty and unique: '{}'",
                span.id
            )));
        }
        if span.start_ms >= span.end_ms || span.end_ms > source_duration_ms {
            return Err(AsrError::ArtifactValidation(format!(
                "transcript span '{}' must satisfy 0 <= start_ms < end_ms <= duration_ms (got [{}, {}), duration {})",
                span.id, span.start_ms, span.end_ms, source_duration_ms
            )));
        }
        if span.start_ms < previous_start {
            return Err(AsrError::ArtifactValidation(format!(
                "transcript span '{}' starts before previous span ({} < {})",
                span.id, span.start_ms, previous_start
            )));
        }
        previous_start = span.start_ms;

        if span.words.is_empty() {
            return Err(AsrError::ArtifactValidation(format!(
                "transcript span '{}' has no native word timestamps",
                span.id
            )));
        }

        let mut word_start = span.start_ms;
        for word in &span.words {
            if word.start_ms < word_start
                || word.start_ms > word.end_ms
                || word.end_ms > span.end_ms
            {
                return Err(AsrError::ArtifactValidation(format!(
                    "word '{}' in span '{}' has non-monotonic or out-of-bounds timestamps [{}, {}] inside [{}, {}] (prev start {})",
                    word.text,
                    span.id,
                    word.start_ms,
                    word.end_ms,
                    span.start_ms,
                    span.end_ms,
                    word_start
                )));
            }
            word_start = word.start_ms;
        }
    }

    Ok(())
}

/// Writes `artifact` as pretty-printed JSON to a sibling temporary file, syncs it,
/// and atomically renames it over `path`. Removes the temporary file on error.
pub fn write_artifact_atomic(path: &Path, artifact: &HelperArtifact) -> Result<(), AsrError> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|source| AsrError::Io {
        context: format!("create output directory {}", parent.display()),
        source,
    })?;
    let file_name = path
        .file_name()
        .ok_or_else(|| AsrError::InvalidArgument("output path must name a file".to_owned()))?
        .to_string_lossy();
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_path = parent.join(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));

    let write_result = (|| -> Result<(), AsrError> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .map_err(|source| AsrError::Io {
                context: format!("create temporary artifact {}", temp_path.display()),
                source,
            })?;
        serde_json::to_writer_pretty(&mut file, artifact)?;
        file.write_all(b"\n").map_err(|source| AsrError::Io {
            context: format!("write newline to {}", temp_path.display()),
            source,
        })?;
        file.sync_all().map_err(|source| AsrError::Io {
            context: format!("sync temporary artifact {}", temp_path.display()),
            source,
        })?;
        drop(file);
        fs::rename(&temp_path, path).map_err(|source| AsrError::Io {
            context: format!(
                "rename temporary artifact {} to {}",
                temp_path.display(),
                path.display()
            ),
            source,
        })?;
        Ok(())
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    write_result
}
