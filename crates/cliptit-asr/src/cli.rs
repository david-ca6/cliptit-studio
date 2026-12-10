use std::path::PathBuf;

use crate::AsrError;
use crate::audio::{MAX_CHUNK_MS, MIN_CHUNK_MS};
use crate::model_family::{CATALOG, DevicePreference, ModelFamily};

/// Parsed CLI action for the `cliptit-asr` binary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliAction {
    Help,
    Version,
    ListModels,
    Transcribe(TranscribeCliArgs),
}

/// Validated arguments for running native local ASR transcription.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscribeCliArgs {
    pub source_duration_ms: Option<u64>,
    pub input: PathBuf,
    pub model: PathBuf,
    pub family: ModelFamily,
    pub output: PathBuf,
    pub source_id: String,
    pub language: Option<String>,
    pub device: DevicePreference,
    pub chunk_ms: u64,
    pub ffmpeg: String,
    pub model_revision: Option<String>,
}

/// Parses command-line arguments (excluding `argv[0]`).
pub fn parse_args<I, S>(args: I) -> Result<CliAction, AsrError>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let raw: Vec<String> = args.into_iter().map(Into::into).collect();
    if raw.is_empty() {
        return Ok(CliAction::Help);
    }

    let mut input: Option<PathBuf> = None;
    let mut model: Option<PathBuf> = None;
    let mut family: Option<ModelFamily> = None;
    let mut output: Option<PathBuf> = None;
    let mut source_id: Option<String> = None;
    let mut language: Option<String> = None;
    let mut device = DevicePreference::Auto;
    let mut chunk_ms = MAX_CHUNK_MS;
    let mut ffmpeg = "ffmpeg".to_owned();
    let mut model_revision: Option<String> = None;
    let mut source_duration_ms = None;

    let mut idx = 0_usize;
    while idx < raw.len() {
        let arg = &raw[idx];
        match arg.as_str() {
            "-h" | "--help" => return Ok(CliAction::Help),
            "-V" | "--version" => return Ok(CliAction::Version),
            "--list-models" => return Ok(CliAction::ListModels),
            _ => {}
        }

        let (flag, inline_value) = match arg.split_once('=') {
            Some((left, right)) if left.starts_with("--") => (left, Some(right.to_owned())),
            _ => (arg.as_str(), None),
        };

        let mut next_value = |name: &str| -> Result<String, AsrError> {
            if let Some(value) = inline_value.clone() {
                if value.is_empty() {
                    return Err(AsrError::InvalidArgument(format!(
                        "{name} requires a non-empty value"
                    )));
                }
                return Ok(value);
            }
            idx += 1;
            let value = raw
                .get(idx)
                .ok_or_else(|| AsrError::InvalidArgument(format!("missing value for {name}")))?;
            if value.is_empty() {
                return Err(AsrError::InvalidArgument(format!(
                    "{name} requires a non-empty value"
                )));
            }
            Ok(value.clone())
        };

        match flag {
            "-i" | "--input" => input = Some(PathBuf::from(next_value("--input")?)),
            "-m" | "--model" => model = Some(PathBuf::from(next_value("--model")?)),
            "-f" | "--family" => {
                let value = next_value("--family")?;
                family = Some(value.parse()?);
            }
            "-o" | "--output" => output = Some(PathBuf::from(next_value("--output")?)),
            "--source-id" => source_id = Some(next_value("--source-id")?),
            "--language" => {
                let value = next_value("--language")?;
                if value.eq_ignore_ascii_case("auto") {
                    language = None;
                } else {
                    language = Some(value);
                }
            }
            "--device" => {
                let value = next_value("--device")?;
                device = value.parse()?;
            }
            "--chunk-ms" => {
                let value = next_value("--chunk-ms")?;
                let parsed: u64 = value.parse().map_err(|_| {
                    AsrError::InvalidArgument(format!(
                        "--chunk-ms must be an integer between {MIN_CHUNK_MS} and {MAX_CHUNK_MS} (got '{value}')"
                    ))
                })?;
                if !(MIN_CHUNK_MS..=MAX_CHUNK_MS).contains(&parsed) {
                    return Err(AsrError::InvalidArgument(format!(
                        "--chunk-ms must be between {MIN_CHUNK_MS} and {MAX_CHUNK_MS} (got {parsed})"
                    )));
                }
                chunk_ms = parsed;
            }
            "--ffmpeg" => ffmpeg = next_value("--ffmpeg")?,
            "--model-revision" => model_revision = Some(next_value("--model-revision")?),
            "--source-duration-ms" => {
                let value = next_value("--source-duration-ms")?;
                let duration: u64 = value.parse().map_err(|_| {
                    AsrError::InvalidArgument(
                        "--source-duration-ms must be a positive integer".into(),
                    )
                })?;
                if duration == 0 || duration > i64::MAX as u64 / 16 {
                    return Err(AsrError::InvalidArgument(
                        "--source-duration-ms must be positive and fit the 16 kHz sample clock"
                            .into(),
                    ));
                }
                source_duration_ms = Some(duration);
            }
            other => {
                return Err(AsrError::InvalidArgument(format!(
                    "unknown argument '{other}' (run with --help for usage)"
                )));
            }
        }
        idx += 1;
    }

    let input = input.ok_or_else(|| {
        AsrError::InvalidArgument("missing required argument --input <MEDIA_PATH>".to_owned())
    })?;
    let model = model.ok_or_else(|| {
        AsrError::InvalidArgument("missing required argument --model <LOCAL_GGUF_PATH>".to_owned())
    })?;
    let family = family.ok_or_else(|| {
        AsrError::InvalidArgument(
            "missing required argument --family <parakeet|cohere-transcribe-2|cohere-transcribe-2-nano>"
                .to_owned(),
        )
    })?;
    let output = output.ok_or_else(|| {
        AsrError::InvalidArgument(
            "missing required argument --output <ARTIFACT_JSON_PATH>".to_owned(),
        )
    })?;
    let source_id = source_id.ok_or_else(|| {
        AsrError::InvalidArgument("missing required argument --source-id <SOURCE_ID>".to_owned())
    })?;
    if source_id.trim().is_empty() {
        return Err(AsrError::InvalidArgument(
            "--source-id must not be blank".to_owned(),
        ));
    }

    Ok(CliAction::Transcribe(TranscribeCliArgs {
        source_duration_ms,
        input,
        model,
        family,
        output,
        source_id,
        language,
        device,
        chunk_ms,
        ffmpeg,
        model_revision,
    }))
}

/// Formats ASCII `--help` text for `cliptit-asr`.
pub fn help_text() -> String {
    format!(
        "\
cliptit-asr {version} -- Native Rust ASR helper for CliptIt Studio

USAGE:
  cliptit-asr --input <MEDIA_PATH> --model <LOCAL_GGUF_PATH> \\
              --family <FAMILY> --output <ARTIFACT_JSON_PATH> \\
              --source-id <SOURCE_ID> [OPTIONS]

REQUIRED OPTIONS:
  -i, --input <PATH>          Input media file (decoded by ffmpeg to 16 kHz mono PCM)
  -m, --model <PATH>          Existing local GGUF model file (never auto-downloaded)
  -f, --family <FAMILY>       Model family: parakeet | cohere-transcribe-2 | cohere-transcribe-2-nano
  -o, --output <PATH>         Output path for the versioned helper artifact JSON
      --source-id <ID>        Non-empty source identifier written into the artifact

OPTIONS:
      --language <ISO|auto>   Optional ISO language hint (default: auto)
      --device <auto|gpu|cpu> Compute backend preference (default: auto)
      --chunk-ms <MS>         Max chunk duration in ms, {min_ms}..={max_ms} (default: {max_ms})
      --source-duration-ms <MS> Pad or trim decoded audio to the editor source clock
      --ffmpeg <PATH>         Path to ffmpeg executable (default: ffmpeg)
      --model-revision <REV>  Optional model revision string recorded in provenance
      --list-models           Print supported families, pinned HEX GGUF references, and licenses
  -V, --version               Print version information
  -h, --help                  Print this help text

NOTES:
  - Native word timestamps (TimestampLevel::Word) are required; timings are never fabricated.
  - Model loading is strictly explicit and local; no weights are downloaded automatically.
  - FFmpeg is invoked as an external process via argument arrays and terminated on error/cancel.
  - Inspired by HEX (MIT, https://github.com/anomalyco/hex) and powered by
    anomalyco/transcribe.cpp 0.6.0 (MIT).
",
        version = env!("CARGO_PKG_VERSION"),
        min_ms = MIN_CHUNK_MS,
        max_ms = MAX_CHUNK_MS,
    )
}

/// Formats ASCII `--version` text.
pub fn version_text() -> String {
    format!(
        "cliptit-asr {} (transcribe-cpp {})",
        env!("CARGO_PKG_VERSION"),
        transcribe_cpp::compiled_version()
    )
}

/// Formats ASCII `--list-models` catalog and license table.
pub fn list_models_text() -> String {
    let mut out = String::from(
        "Supported local GGUF model families (explicit local files only; never auto-downloaded):\n\n",
    );
    for entry in CATALOG {
        out.push_str(&format!(
            "- {} (family: {}, arch: {}, variant: {})\n  file: {} ({} bytes)\n  hf_repo: {} @ {}\n  sha256: {}\n  license: {}\n",
            entry.model_id,
            entry.family,
            entry.architecture,
            entry.variant,
            entry.filename,
            entry.bytes,
            entry.repository,
            entry.revision,
            entry.sha256,
            entry.license,
        ));
    }
    out.push_str(
        "\nAttribution: Adapted from HEX (MIT, anomalyco/hex) and anomalyco/transcribe.cpp 0.6.0 (MIT).\n",
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_required_and_optional_flags() {
        let action = parse_args([
            "--input",
            "/tmp/vod.mp4",
            "--model=/models/cohere-transcribe-2.0-nano-Q8_0.gguf",
            "--family",
            "cohere-transcribe-2-nano",
            "--output",
            "/tmp/out.json",
            "--source-id",
            "src-42",
            "--language",
            "ja",
            "--device",
            "cpu",
            "--chunk-ms",
            "15000",
            "--ffmpeg",
            "/opt/homebrew/bin/ffmpeg",
            "--model-revision",
            "e964315c",
            "--source-duration-ms",
            "6023",
        ])
        .unwrap();

        assert_eq!(
            action,
            CliAction::Transcribe(TranscribeCliArgs {
                source_duration_ms: Some(6023),
                input: PathBuf::from("/tmp/vod.mp4"),
                model: PathBuf::from("/models/cohere-transcribe-2.0-nano-Q8_0.gguf"),
                family: ModelFamily::CohereTranscribe2Nano,
                output: PathBuf::from("/tmp/out.json"),
                source_id: "src-42".to_owned(),
                language: Some("ja".to_owned()),
                device: DevicePreference::Cpu,
                chunk_ms: 15_000,
                ffmpeg: "/opt/homebrew/bin/ffmpeg".to_owned(),
                model_revision: Some("e964315c".to_owned()),
            })
        );
    }

    #[test]
    fn help_version_and_list_models_work() {
        assert_eq!(parse_args::<[&str; 0], &str>([]).unwrap(), CliAction::Help);
        assert_eq!(parse_args(["--help"]).unwrap(), CliAction::Help);
        assert_eq!(parse_args(["-V"]).unwrap(), CliAction::Version);
        assert_eq!(
            parse_args(["--list-models"]).unwrap(),
            CliAction::ListModels
        );
        assert!(help_text().is_ascii());
        assert!(list_models_text().is_ascii());
    }

    #[test]
    fn rejects_missing_or_invalid_arguments() {
        assert!(parse_args(["--input", "a.wav"]).is_err());
        assert!(
            parse_args([
                "--input",
                "a.wav",
                "--model",
                "m.gguf",
                "--family",
                "parakeet",
                "--output",
                "out.json",
                "--source-id",
                "   ",
            ])
            .is_err()
        );
        assert!(
            parse_args([
                "--input",
                "a.wav",
                "--model",
                "m.gguf",
                "--family",
                "parakeet",
                "--output",
                "out.json",
                "--source-id",
                "src-1",
                "--chunk-ms",
                "35000",
            ])
            .is_err()
        );
        assert!(parse_args(["--unknown-flag"]).is_err());
    }
}
