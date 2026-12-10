use std::path::Path;
use std::sync::OnceLock;

use transcribe_cpp::{
    Backend, BackendMask, DeviceType, Error as TranscribeError, Model, ModelOptions, RunOptions,
    SessionOptions, TimestampKind,
};

use crate::model_family::{
    DevicePreference, ModelFamily, ModelMetadata, TimestampLevel, derive_model_id,
    trailing_silence_samples_for_variant, validate_model_metadata,
};
use crate::timing::{RawChunkTranscript, RawSegment, RawWord};
use crate::{AsrError, CancelFlag};

/// Immutable metadata about a loaded ASR model used for chunk budgeting and provenance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedModelInfo {
    pub model_id: String,
    pub family: ModelFamily,
    pub gguf_architecture: String,
    pub gguf_variant: String,
    pub runtime: String,
    pub device: String,
    pub native_sample_rate: u32,
    pub max_timestamp_level: TimestampLevel,
    pub max_audio_ms: Option<u64>,
    pub supports_language_detect: bool,
    pub effective_language_hint: Option<String>,
    pub trailing_silence_samples: usize,
    pub model_file_bytes: Option<u64>,
}

/// Backend interface for running chunked inference with native word timestamps.
pub trait AsrBackend {
    fn info(&self) -> &LoadedModelInfo;

    /// Runs inference on one padded 16 kHz mono PCM chunk and returns model-native timings.
    fn transcribe_chunk(
        &mut self,
        samples: &[f32],
        cancel: Option<&CancelFlag>,
    ) -> Result<RawChunkTranscript, AsrError>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BackendInitMode {
    All,
    CpuOnly,
}

static BACKEND_INIT: OnceLock<BackendInitMode> = OnceLock::new();

fn ensure_backends_initialized(preference: DevicePreference) -> Result<BackendInitMode, AsrError> {
    if let Some(&mode) = BACKEND_INIT.get() {
        if preference == DevicePreference::Gpu && mode == BackendInitMode::CpuOnly {
            return Err(AsrError::BackendInit(
                "process already initialized transcribe-cpp in CPU-only mode; restart to use GPU"
                    .to_owned(),
            ));
        }
        return Ok(mode);
    }

    transcribe_cpp::init_logging();

    let mode = if preference == DevicePreference::Cpu {
        transcribe_cpp::init_backends_with(None::<&Path>, BackendMask::for_backend(Backend::Cpu))
            .map_err(|error| {
            AsrError::BackendInit(format!("could not initialize CPU backend: {error}"))
        })?;
        BackendInitMode::CpuOnly
    } else {
        transcribe_cpp::init_backends_default().map_err(|error| {
            AsrError::BackendInit(format!(
                "could not initialize transcribe-cpp backends: {error}"
            ))
        })?;
        // Enumerate devices once up front so backend drivers initialize before model load.
        let _ = transcribe_cpp::devices();
        BackendInitMode::All
    };

    Ok(*BACKEND_INIT.get_or_init(|| mode))
}

fn session_options_for_device(device_type: DeviceType) -> SessionOptions {
    // Matches HEX (`gguf_session.rs`): on GPU/iGPU only the per-token decoder runs on CPU,
    // so keeping n_threads = 1 avoids spin-wait contention.
    match device_type {
        DeviceType::Gpu | DeviceType::Igpu => SessionOptions {
            n_threads: 1,
            ..Default::default()
        },
        _ => SessionOptions::default(),
    }
}

/// Native `transcribe-cpp` 0.6.0 backend supporting Parakeet and Cohere Transcribe 2 / Nano.
///
/// Mirrors HEX's `OfflineGgufSession` design: rotates `transcribe_cpp::Session` on every chunk
/// so `ggml` scheduler scratch buffers never accumulate across multi-hour sources.
pub struct TranscribeCppBackend {
    model: Model,
    session_options: SessionOptions,
    run_options: RunOptions,
    info: LoadedModelInfo,
}

impl TranscribeCppBackend {
    /// Explicitly loads a local GGUF model from `model_path` and validates it against `family`.
    /// Never downloads model files or contacts the network.
    pub fn load(
        model_path: &Path,
        family: ModelFamily,
        device_preference: DevicePreference,
        requested_language: Option<&str>,
    ) -> Result<Self, AsrError> {
        if !model_path.exists() {
            return Err(AsrError::ModelNotFound(model_path.to_path_buf()));
        }
        let metadata = std::fs::metadata(model_path).map_err(|source| AsrError::Io {
            context: format!("inspect local GGUF model {}", model_path.display()),
            source,
        })?;
        if !metadata.is_file() {
            return Err(AsrError::InvalidArgument(format!(
                "model path is not a regular file: {}",
                model_path.display()
            )));
        }

        let init_mode = ensure_backends_initialized(device_preference)?;

        let model = load_model_with_preference(model_path, device_preference, init_mode)?;

        let architecture = model.arch();
        let variant = model.variant();
        let capabilities = model
            .capabilities()
            .map_err(|error| AsrError::ModelLoad(format!("read GGUF capabilities: {error}")))?;
        let max_timestamp_level =
            TimestampLevel::from_transcribe_kind(capabilities.max_timestamp_kind);

        let effective_language_hint = validate_model_metadata(
            family,
            &ModelMetadata {
                architecture: &architecture,
                variant: &variant,
                native_sample_rate: capabilities.native_sample_rate,
                max_timestamp_level,
                supports_language_detect: capabilities.supports_language_detect,
                supported_languages: &capabilities.languages,
            },
            requested_language,
        )?;

        let device = model
            .device()
            .map_err(|error| AsrError::ModelLoad(format!("query resolved device: {error}")))?;
        let session_options = session_options_for_device(device.device_type);

        // Verify a session can be opened before streaming audio.
        let probe_session = model.session_with(&session_options).map_err(|error| {
            AsrError::ModelLoad(format!("open initial inference session: {error}"))
        })?;
        drop(probe_session);

        let backend_name = model.backend();
        let runtime = format!(
            "transcribe-cpp/{} ({})",
            transcribe_cpp::compiled_version(),
            if backend_name.is_empty() {
                device.kind.as_str()
            } else {
                backend_name.as_str()
            }
        );
        let device_description = if device.description.is_empty() {
            device.name.clone()
        } else {
            device.description.clone()
        };

        let model_id = derive_model_id(family, &architecture, &variant);
        let trailing_silence_samples = trailing_silence_samples_for_variant(family, &variant);
        let max_audio_ms =
            (capabilities.max_audio_ms > 0).then_some(capabilities.max_audio_ms as u64);

        let run_options = RunOptions {
            timestamps: TimestampKind::Word,
            language: effective_language_hint.clone(),
            ..Default::default()
        };

        let info = LoadedModelInfo {
            model_id,
            family,
            gguf_architecture: architecture,
            gguf_variant: variant,
            runtime,
            device: device_description,
            native_sample_rate: capabilities.native_sample_rate as u32,
            max_timestamp_level,
            max_audio_ms,
            supports_language_detect: capabilities.supports_language_detect,
            effective_language_hint,
            trailing_silence_samples,
            model_file_bytes: Some(metadata.len()),
        };

        Ok(Self {
            model,
            session_options,
            run_options,
            info,
        })
    }
}

fn load_model_with_preference(
    model_path: &Path,
    preference: DevicePreference,
    init_mode: BackendInitMode,
) -> Result<Model, AsrError> {
    let primary_backend = match preference {
        DevicePreference::Cpu => Backend::Cpu,
        DevicePreference::Auto if init_mode == BackendInitMode::CpuOnly => Backend::Cpu,
        DevicePreference::Auto => Backend::Auto,
        DevicePreference::Gpu => {
            #[cfg(all(target_os = "macos", feature = "metal"))]
            {
                Backend::Metal
            }
            #[cfg(all(not(all(target_os = "macos", feature = "metal")), feature = "vulkan"))]
            {
                Backend::Vulkan
            }
            #[cfg(all(
                not(all(target_os = "macos", feature = "metal")),
                not(feature = "vulkan"),
                feature = "cuda"
            ))]
            {
                Backend::Cuda
            }
            #[cfg(not(any(
                all(target_os = "macos", feature = "metal"),
                feature = "vulkan",
                feature = "cuda"
            )))]
            {
                return Err(AsrError::BackendInit(
                    "GPU device was requested, but cliptit-asr was compiled without a GPU backend feature (metal/vulkan/cuda)"
                        .to_owned(),
                ));
            }
        }
    };

    let options = ModelOptions {
        backend: primary_backend,
        ..Default::default()
    };

    match Model::load_with(model_path, &options) {
        Ok(model) => Ok(model),
        Err(gpu_error)
            if preference == DevicePreference::Auto && primary_backend != Backend::Cpu =>
        {
            eprintln!(
                "cliptit-asr: warning: GPU/Auto model load failed ({gpu_error}); retrying on CPU"
            );
            Model::load_with(
                model_path,
                &ModelOptions {
                    backend: Backend::Cpu,
                    ..Default::default()
                },
            )
            .map_err(|cpu_error| {
                AsrError::ModelLoad(format!(
                    "load {} failed on Auto ({gpu_error}) and CPU fallback ({cpu_error})",
                    model_path.display()
                ))
            })
        }
        Err(error) => Err(AsrError::ModelLoad(format!(
            "load {} on {:?}: {error}",
            model_path.display(),
            primary_backend
        ))),
    }
}

impl AsrBackend for TranscribeCppBackend {
    fn info(&self) -> &LoadedModelInfo {
        &self.info
    }

    fn transcribe_chunk(
        &mut self,
        samples: &[f32],
        cancel: Option<&CancelFlag>,
    ) -> Result<RawChunkTranscript, AsrError> {
        if let Some(flag) = cancel {
            flag.check()?;
        }

        // Rotate the native session per chunk so scratch buffers are freed between chunks.
        let mut session = self
            .model
            .session_with(&self.session_options)
            .map_err(|error| AsrError::Inference(format!("create chunk session: {error}")))?;

        if let Some(flag) = cancel {
            session.set_cancel_token(flag.as_transcribe_token());
        }

        let outcome = session.run(samples, &self.run_options);
        drop(session);

        let transcript = match outcome {
            Ok(transcript) => transcript,
            Err(TranscribeError::Aborted { .. }) => return Err(AsrError::Cancelled),
            // A VOD transcript must not report an incomplete chunk as complete.
            // The generic error branch keeps truncation/repetition as failed jobs.
            Err(TranscribeError::InputTooShort(_)) => transcribe_cpp::Transcript::default(),
            Err(error) => {
                if cancel.is_some_and(CancelFlag::is_cancelled) {
                    return Err(AsrError::Cancelled);
                }
                return Err(AsrError::Inference(error.to_string()));
            }
        };

        Ok(convert_transcript(transcript))
    }
}

fn convert_transcript(transcript: transcribe_cpp::Transcript) -> RawChunkTranscript {
    let timestamp_level = TimestampLevel::from_transcribe_kind(transcript.timestamp_kind);
    let segments = transcript
        .segments
        .into_iter()
        .map(|segment| RawSegment {
            t0_ms: segment.t0_ms,
            t1_ms: segment.t1_ms,
            first_word: segment.first_word,
            n_words: segment.n_words,
            text: segment.text,
        })
        .collect();
    let words = transcript
        .words
        .into_iter()
        .map(|word| RawWord {
            t0_ms: word.t0_ms,
            t1_ms: word.t1_ms,
            seg_index: word.seg_index,
            text: word.text,
        })
        .collect();

    RawChunkTranscript {
        text: transcript.text,
        language: transcript.language,
        timestamp_level,
        segments,
        words,
    }
}
