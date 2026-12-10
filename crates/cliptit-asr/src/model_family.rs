use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::AsrError;

/// Supported local GGUF model families for CliptIt Studio ASR.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelFamily {
    /// NVIDIA Parakeet family (`general.architecture == "parakeet"`), including
    /// Parakeet TDT 0.6B v2, Parakeet TDT 0.6B v3, and Parakeet Unified English 0.6B.
    Parakeet,
    /// Cohere Transcribe 2.0 2.15B (`general.architecture == "cohere_v2"`).
    CohereTranscribe2,
    /// Cohere Transcribe 2.0 Nano 0.45B (`general.architecture == "cohere_v2"`).
    CohereTranscribe2Nano,
}

impl ModelFamily {
    /// Canonical CLI and artifact identifier for this model family.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Parakeet => "parakeet",
            Self::CohereTranscribe2 => "cohere-transcribe-2",
            Self::CohereTranscribe2Nano => "cohere-transcribe-2-nano",
        }
    }

    /// Expected `general.architecture` string inside the GGUF file.
    pub const fn expected_gguf_architecture(self) -> &'static str {
        match self {
            Self::Parakeet => "parakeet",
            Self::CohereTranscribe2 | Self::CohereTranscribe2Nano => "cohere_v2",
        }
    }

    /// Maximum safe audio window (ms) recommended for this model family.
    /// The pipeline additionally caps all chunks at `MAX_CHUNK_MS` (30,000 ms).
    pub const fn recommended_max_audio_ms(self) -> u64 {
        match self {
            Self::Parakeet => 30_000,
            Self::CohereTranscribe2 | Self::CohereTranscribe2Nano => 30_000,
        }
    }

    /// Whether this family accepts an explicit language hint in `RunOptions`.
    /// Parakeet TDT v2/v3 and Unified English do not take a language hint;
    /// Cohere Transcribe 2 / Nano support 14 languages with optional hints or auto-detect.
    pub const fn accepts_language_hint(self) -> bool {
        match self {
            Self::Parakeet => false,
            Self::CohereTranscribe2 | Self::CohereTranscribe2Nano => true,
        }
    }

    /// Returns all supported canonical family variants.
    pub const fn all() -> &'static [Self] {
        &[
            Self::Parakeet,
            Self::CohereTranscribe2,
            Self::CohereTranscribe2Nano,
        ]
    }
}

impl fmt::Display for ModelFamily {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ModelFamily {
    type Err = AsrError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "parakeet"
            | "parakeet-v2"
            | "parakeet-v3"
            | "parakeet-tdt-0.6b-v2"
            | "parakeet-tdt-0.6b-v3"
            | "parakeet-unified-en"
            | "parakeet-unified-en-0.6b" => Ok(Self::Parakeet),
            "cohere-transcribe-2"
            | "cohere-transcribe-2.0"
            | "cohere2"
            | "cohere-v2"
            | "cohere_v2" => Ok(Self::CohereTranscribe2),
            "cohere-transcribe-2-nano"
            | "cohere-transcribe-2.0-nano"
            | "cohere2-nano"
            | "cohere-v2-nano"
            | "cohere-nano" => Ok(Self::CohereTranscribe2Nano),
            other => Err(AsrError::InvalidArgument(format!(
                "unsupported model family '{other}'; expected one of: parakeet, cohere-transcribe-2, cohere-transcribe-2-nano"
            ))),
        }
    }
}

/// Compute device preference for native inference.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DevicePreference {
    /// Prefer Metal/GPU when available, falling back to CPU on load failure.
    #[default]
    Auto,
    /// Require GPU/Metal without silent CPU fallback.
    Gpu,
    /// Force CPU-only backend initialization and execution.
    Cpu,
}

impl DevicePreference {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Gpu => "gpu",
            Self::Cpu => "cpu",
        }
    }
}

impl fmt::Display for DevicePreference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DevicePreference {
    type Err = AsrError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "gpu" | "metal" => Ok(Self::Gpu),
            "cpu" => Ok(Self::Cpu),
            other => Err(AsrError::InvalidArgument(format!(
                "unsupported device preference '{other}'; expected one of: auto, gpu, cpu"
            ))),
        }
    }
}

/// Native timestamp granularity contract adapted from HEX (`src/transcription/transcript.rs`).
/// Timings are always native to the model; word timings are never synthesized from segments.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum TimestampLevel {
    #[default]
    None,
    Segment,
    Word,
}

impl TimestampLevel {
    pub const fn granularity(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Segment => Some("segment"),
            Self::Word => Some("word"),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Segment => "segment",
            Self::Word => "word",
        }
    }

    /// Returns true if a model with native capability `capability` can satisfy `self`.
    pub const fn supported_by(self, capability: Self) -> bool {
        matches!(
            (self, capability),
            (Self::None, _)
                | (Self::Segment, Self::Segment | Self::Word)
                | (Self::Word, Self::Word)
        )
    }

    /// Maps `transcribe_cpp::TimestampKind` to native `TimestampLevel`.
    pub const fn from_transcribe_kind(kind: transcribe_cpp::TimestampKind) -> Self {
        match kind {
            transcribe_cpp::TimestampKind::Word | transcribe_cpp::TimestampKind::Token => {
                Self::Word
            }
            transcribe_cpp::TimestampKind::Segment | transcribe_cpp::TimestampKind::Auto => {
                Self::Segment
            }
            transcribe_cpp::TimestampKind::None => Self::None,
        }
    }
}

/// Trailing silence samples appended for Parakeet Unified English 0.6B (400 ms at 16 kHz),
/// matching HEX (`UNIFIED_ENGLISH_TRAILING_SILENCE_SAMPLES = 6_400`).
pub const UNIFIED_ENGLISH_TRAILING_SILENCE_SAMPLES: usize = 6_400;

/// Returns trailing silence samples required by a loaded model variant.
pub fn trailing_silence_samples_for_variant(family: ModelFamily, variant: &str) -> usize {
    if family == ModelFamily::Parakeet && variant.to_ascii_lowercase().contains("unified-en") {
        UNIFIED_ENGLISH_TRAILING_SILENCE_SAMPLES
    } else {
        0
    }
}

/// GGUF metadata snapshot validated against the requested [`ModelFamily`].
#[derive(Clone, Copy, Debug)]
pub struct ModelMetadata<'a> {
    pub architecture: &'a str,
    pub variant: &'a str,
    pub native_sample_rate: i32,
    pub max_timestamp_level: TimestampLevel,
    pub supports_language_detect: bool,
    pub supported_languages: &'a [String],
}

/// Validates GGUF architecture, variant, sample rate, native word-timestamp capability,
/// and optional language hint against the requested `ModelFamily`.
pub fn validate_model_metadata(
    family: ModelFamily,
    meta: &ModelMetadata<'_>,
    requested_language: Option<&str>,
) -> Result<Option<String>, AsrError> {
    let architecture = meta.architecture;
    let variant = meta.variant;
    let native_sample_rate = meta.native_sample_rate;
    let max_timestamp_level = meta.max_timestamp_level;
    let supports_language_detect = meta.supports_language_detect;
    let supported_languages = meta.supported_languages;
    let expected_arch = family.expected_gguf_architecture();
    if architecture != expected_arch {
        return Err(AsrError::ModelMismatch(format!(
            "GGUF file architecture is '{architecture}' (variant '{variant}'), but family '{family}' requires '{expected_arch}'"
        )));
    }

    let variant_lower = variant.to_ascii_lowercase();
    match family {
        ModelFamily::Parakeet => {}
        ModelFamily::CohereTranscribe2 => {
            if variant_lower.contains("nano") {
                return Err(AsrError::ModelMismatch(format!(
                    "GGUF variant '{variant}' is a Nano model; pass --family cohere-transcribe-2-nano"
                )));
            }
        }
        ModelFamily::CohereTranscribe2Nano => {
            if !variant.is_empty() && !variant_lower.contains("nano") {
                return Err(AsrError::ModelMismatch(format!(
                    "GGUF variant '{variant}' is not a Nano model; pass --family cohere-transcribe-2"
                )));
            }
        }
    }

    if native_sample_rate != 16_000 {
        return Err(AsrError::ModelMismatch(format!(
            "model native sample rate is {native_sample_rate} Hz; cliptit-asr requires 16000 Hz"
        )));
    }

    if !TimestampLevel::Word.supported_by(max_timestamp_level) {
        return Err(AsrError::UnsupportedWordTimestamps(format!(
            "model '{architecture}/{variant}' advertises max timestamp level '{}' (word timestamps are required and never fabricated)",
            max_timestamp_level.as_str()
        )));
    }

    let normalized_lang = requested_language
        .map(str::trim)
        .filter(|lang| !lang.is_empty() && !lang.eq_ignore_ascii_case("auto"))
        .map(str::to_ascii_lowercase);

    if let Some(lang) = normalized_lang {
        if !supported_languages.is_empty()
            && !supported_languages
                .iter()
                .any(|entry| entry.eq_ignore_ascii_case(&lang))
        {
            return Err(AsrError::InvalidArgument(format!(
                "language '{lang}' is not in model supported languages: {}",
                supported_languages.join(", ")
            )));
        }
        if family.accepts_language_hint() {
            return Ok(Some(lang));
        }
        // Parakeet TDT models auto-detect without a language hint; pass None to transcribe.cpp
        // after checking that the requested language is supported by the loaded model.
        return Ok(None);
    }

    if family.accepts_language_hint() && !supports_language_detect {
        return Err(AsrError::InvalidArgument(format!(
            "model '{architecture}/{variant}' does not advertise automatic language detection; pass --language <iso>"
        )));
    }

    Ok(None)
}

/// Informational catalog record mirroring HEX's pinned GGUF artifacts.
/// CliptIt Studio never downloads model weights automatically.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CatalogEntry {
    pub model_id: &'static str,
    pub family: ModelFamily,
    pub architecture: &'static str,
    pub variant: &'static str,
    pub filename: &'static str,
    pub repository: &'static str,
    pub revision: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
    pub license: &'static str,
}

/// Pinned HEX GGUF references for supported Parakeet and Cohere Transcribe 2 / Nano models.
pub const CATALOG: &[CatalogEntry] = &[
    CatalogEntry {
        model_id: "parakeet-tdt-0.6b-v2",
        family: ModelFamily::Parakeet,
        architecture: "parakeet",
        variant: "tdt-0.6b-v2",
        filename: "parakeet-tdt-0.6b-v2-Q8_0.gguf",
        repository: "handy-computer/parakeet-tdt-0.6b-v2-gguf",
        revision: "07cee0616125a08ef619729bb47f40ef747e4bc4",
        bytes: 729_574_912,
        sha256: "f0d0e99cebb6d3b83f1f7069b82b5d3c2e39a54545b0da039cb4bafd9c4e5caa",
        license: "CC BY 4.0",
    },
    CatalogEntry {
        model_id: "parakeet-tdt-0.6b-v3",
        family: ModelFamily::Parakeet,
        architecture: "parakeet",
        variant: "tdt-0.6b-v3",
        filename: "parakeet-tdt-0.6b-v3-Q8_0.gguf",
        repository: "handy-computer/parakeet-tdt-0.6b-v3-gguf",
        revision: "85ac09ea12fc4b1112fa76810059364bc6adc9de",
        bytes: 739_508_576,
        sha256: "5859f77944efcd8eafa23a6350731960b2b55b2203df51f319665c807d802cc7",
        license: "CC BY 4.0",
    },
    CatalogEntry {
        model_id: "parakeet-unified-en-0.6b",
        family: ModelFamily::Parakeet,
        architecture: "parakeet",
        variant: "unified-en-0.6b",
        filename: "parakeet-unified-en-0.6b-Q8_0.gguf",
        repository: "handy-computer/parakeet-unified-en-0.6b-gguf",
        revision: "7e948f21b7bdbac698d3318db9d350f1096f3b6c",
        bytes: 731_357_568,
        sha256: "4b50b6dd862bf6e346929aaf4f5eaacec003bfa3f56462d6c874b41ef2f38795",
        license: "NVIDIA Open Model License",
    },
    CatalogEntry {
        model_id: "cohere-transcribe-2.0",
        family: ModelFamily::CohereTranscribe2,
        architecture: "cohere_v2",
        variant: "cohere-transcribe-2.0",
        filename: "cohere-transcribe-2.0-Q8_0.gguf",
        repository: "handy-computer/cohere-transcribe-2.0-gguf",
        revision: "c5ee570b152bafdede71a08da15a10526d889209",
        bytes: 2_352_361_856,
        sha256: "5541edf296d1c2eac72aa299d653ad750dc1161c8986e1a3df560c3f1507d9ca",
        license: "Apache-2.0",
    },
    CatalogEntry {
        model_id: "cohere-transcribe-2.0-nano",
        family: ModelFamily::CohereTranscribe2Nano,
        architecture: "cohere_v2",
        variant: "cohere-transcribe-2.0-nano",
        filename: "cohere-transcribe-2.0-nano-Q8_0.gguf",
        repository: "handy-computer/cohere-transcribe-2.0-nano-gguf",
        revision: "e964315c3683c5c767418452ccce0819f455ac11",
        bytes: 527_797_280,
        sha256: "2afb16bce03e75f2c25aefc3dbc0eaba8734a98a6ddb3bba50147d6b6fcbcd89",
        license: "Apache-2.0",
    },
];

/// Derives a canonical provenance `model_id` from loaded GGUF metadata.
pub fn derive_model_id(family: ModelFamily, architecture: &str, variant: &str) -> String {
    if let Some(entry) = CATALOG
        .iter()
        .find(|entry| entry.architecture == architecture && entry.variant == variant)
    {
        return entry.model_id.to_owned();
    }
    if variant.trim().is_empty() {
        family.as_str().to_owned()
    } else if variant.starts_with(architecture) || variant.starts_with("cohere") {
        variant.to_owned()
    } else {
        format!("{architecture}-{variant}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_family_parses_canonical_and_aliases() {
        assert_eq!(
            "parakeet".parse::<ModelFamily>().unwrap(),
            ModelFamily::Parakeet
        );
        assert_eq!(
            "parakeet-tdt-0.6b-v3".parse::<ModelFamily>().unwrap(),
            ModelFamily::Parakeet
        );
        assert_eq!(
            "cohere-transcribe-2".parse::<ModelFamily>().unwrap(),
            ModelFamily::CohereTranscribe2
        );
        assert_eq!(
            "cohere-v2".parse::<ModelFamily>().unwrap(),
            ModelFamily::CohereTranscribe2
        );
        assert_eq!(
            "cohere-transcribe-2-nano".parse::<ModelFamily>().unwrap(),
            ModelFamily::CohereTranscribe2Nano
        );
        assert_eq!(
            "cohere-nano".parse::<ModelFamily>().unwrap(),
            ModelFamily::CohereTranscribe2Nano
        );
        assert!("whisper".parse::<ModelFamily>().is_err());
    }

    #[test]
    fn timestamp_level_never_downgrades_or_fabricates() {
        assert!(TimestampLevel::Word.supported_by(TimestampLevel::Word));
        assert!(!TimestampLevel::Word.supported_by(TimestampLevel::Segment));
        assert!(!TimestampLevel::Word.supported_by(TimestampLevel::None));
        assert!(TimestampLevel::Segment.supported_by(TimestampLevel::Word));
        assert_eq!(
            TimestampLevel::from_transcribe_kind(transcribe_cpp::TimestampKind::Word),
            TimestampLevel::Word
        );
        assert_eq!(
            TimestampLevel::from_transcribe_kind(transcribe_cpp::TimestampKind::Token),
            TimestampLevel::Word
        );
        assert_eq!(
            TimestampLevel::from_transcribe_kind(transcribe_cpp::TimestampKind::Segment),
            TimestampLevel::Segment
        );
    }

    #[test]
    fn validate_model_metadata_checks_arch_variant_and_word_timestamps() {
        let langs = vec!["en".to_owned(), "ja".to_owned()];
        assert_eq!(
            validate_model_metadata(
                ModelFamily::CohereTranscribe2Nano,
                &ModelMetadata {
                    architecture: "cohere_v2",
                    variant: "cohere-transcribe-2.0-nano",
                    native_sample_rate: 16_000,
                    max_timestamp_level: TimestampLevel::Word,
                    supports_language_detect: true,
                    supported_languages: &langs,
                },
                Some("ja"),
            )
            .unwrap(),
            Some("ja".to_owned())
        );

        // Wrong family for nano weights fails.
        assert!(matches!(
            validate_model_metadata(
                ModelFamily::CohereTranscribe2,
                &ModelMetadata {
                    architecture: "cohere_v2",
                    variant: "cohere-transcribe-2.0-nano",
                    native_sample_rate: 16_000,
                    max_timestamp_level: TimestampLevel::Word,
                    supports_language_detect: true,
                    supported_languages: &langs,
                },
                None,
            ),
            Err(AsrError::ModelMismatch(_))
        ));

        // Segment-only model is rejected because word timings are mandatory.
        assert!(matches!(
            validate_model_metadata(
                ModelFamily::Parakeet,
                &ModelMetadata {
                    architecture: "parakeet",
                    variant: "tdt-0.6b-v3",
                    native_sample_rate: 16_000,
                    max_timestamp_level: TimestampLevel::Segment,
                    supports_language_detect: false,
                    supported_languages: &langs,
                },
                None,
            ),
            Err(AsrError::UnsupportedWordTimestamps(_))
        ));

        // Wrong sample rate is rejected.
        assert!(matches!(
            validate_model_metadata(
                ModelFamily::Parakeet,
                &ModelMetadata {
                    architecture: "parakeet",
                    variant: "tdt-0.6b-v3",
                    native_sample_rate: 8_000,
                    max_timestamp_level: TimestampLevel::Word,
                    supports_language_detect: false,
                    supported_languages: &langs,
                },
                None,
            ),
            Err(AsrError::ModelMismatch(_))
        ));
    }

    #[test]
    fn unified_english_gets_trailing_silence_padding() {
        assert_eq!(
            trailing_silence_samples_for_variant(ModelFamily::Parakeet, "unified-en-0.6b"),
            UNIFIED_ENGLISH_TRAILING_SILENCE_SAMPLES
        );
        assert_eq!(
            trailing_silence_samples_for_variant(ModelFamily::Parakeet, "tdt-0.6b-v3"),
            0
        );
        assert_eq!(
            trailing_silence_samples_for_variant(
                ModelFamily::CohereTranscribe2Nano,
                "cohere-transcribe-2.0-nano"
            ),
            0
        );
    }
}
