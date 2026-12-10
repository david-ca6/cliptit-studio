//! Native Rust ASR library for CliptIt Studio.
//!
//! Wraps HEX's pinned `anomalyco/transcribe.cpp` (`0.6.0`) to transcribe media with real
//! model-native word timestamps for NVIDIA Parakeet and Cohere Transcribe 2 / 2 Nano GGUF
//! models. Model loading is strictly explicit and local; weights are never auto-downloaded.

pub mod artifact;
pub mod audio;
pub mod backend;
pub mod cancel;
pub mod cli;
pub mod error;
mod media_timing;
pub mod model_family;
pub mod timing;

use std::path::{Path, PathBuf};

use serde_json::json;

pub use artifact::{
    HELPER_FORMAT_VERSION, HelperArtifact, Provenance, TRANSCRIPT_ARTIFACT_KIND,
    TranscriptArtifactData, TranscriptSpan, TranscriptWord, validate_artifact,
    write_artifact_atomic,
};
pub use audio::{
    AudioChunk, FfmpegPcmStream, MAX_CHUNK_MS, MAX_CHUNK_SAMPLES, MIN_CHUNK_MS,
    MINIMUM_INFERENCE_SAMPLES, PcmChunker, PcmSource, SlicePcmSource, TARGET_SAMPLE_RATE,
    chunk_ms_to_samples, pad_chunk_for_inference, quiet_cut,
};
pub use backend::{AsrBackend, LoadedModelInfo, TranscribeCppBackend};
pub use cancel::{CancelFlag, install_signal_handler};
pub use error::AsrError;
pub use model_family::{
    CATALOG, CatalogEntry, DevicePreference, ModelFamily, ModelMetadata, TimestampLevel,
    UNIFIED_ENGLISH_TRAILING_SILENCE_SAMPLES, derive_model_id,
    trailing_silence_samples_for_variant, validate_model_metadata,
};
pub use timing::{
    RawChunkTranscript, RawSegment, RawWord, TimelineProjector, chunk_bounds_ms,
    clamp_local_interval, samples_to_ms_ceil, samples_to_ms_floor,
};

/// Configuration for running end-to-end media transcription through `ffmpeg` and `transcribe-cpp`.
#[derive(Clone, Debug)]
pub struct TranscribeRequest {
    /// Optional editor clock. Decode pads or trims to this exact duration.
    pub source_duration_ms: Option<u64>,
    pub input_path: PathBuf,
    pub model_path: PathBuf,
    pub family: ModelFamily,
    pub source_id: String,
    pub language: Option<String>,
    pub device: DevicePreference,
    pub chunk_ms: u64,
    pub ffmpeg_program: String,
    pub model_revision: Option<String>,
}

/// Configuration for running transcription on an arbitrary `PcmSource` and `AsrBackend`.
#[derive(Clone, Debug)]
pub struct PipelineConfig {
    pub source_id: String,
    pub chunk_ms: u64,
    pub use_quiet_cut: bool,
    pub model_revision: Option<String>,
}

/// Measured pipeline work for the helper stderr protocol. Loading has no source time.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct PipelineProgress {
    pub phase: &'static str,
    pub processed_ms: Option<u64>,
    pub chunks_processed: u64,
}

/// Transcribes `request.input_path` by decoding 16 kHz mono PCM via `ffmpeg` and running
/// native `TimestampLevel::Word` inference through `TranscribeCppBackend`.
pub fn transcribe_media(
    request: &TranscribeRequest,
    cancel: Option<&CancelFlag>,
) -> Result<HelperArtifact, AsrError> {
    transcribe_media_with_progress(request, cancel, &mut |_| {})
}

/// Transcribes local media and reports phase changes without estimating percentages.
pub fn transcribe_media_with_progress(
    request: &TranscribeRequest,
    cancel: Option<&CancelFlag>,
    progress: &mut impl FnMut(PipelineProgress),
) -> Result<HelperArtifact, AsrError> {
    validate_source_id(&request.source_id)?;
    let _ = chunk_ms_to_samples(request.chunk_ms)?;
    if !request.input_path.exists() {
        return Err(AsrError::InputNotFound(request.input_path.clone()));
    }
    if !request.model_path.exists() {
        return Err(AsrError::ModelNotFound(request.model_path.clone()));
    }
    if let Some(flag) = cancel {
        flag.check()?;
    }

    progress(PipelineProgress {
        phase: "load_model",
        processed_ms: None,
        chunks_processed: 0,
    });
    let mut backend = TranscribeCppBackend::load(
        &request.model_path,
        request.family,
        request.device,
        request.language.as_deref(),
    )?;

    if let Some(flag) = cancel {
        flag.check()?;
    }

    progress(PipelineProgress {
        phase: "decode",
        processed_ms: Some(0),
        chunks_processed: 0,
    });
    let pcm_stream = FfmpegPcmStream::spawn_with_duration(
        &request.ffmpeg_program,
        &request.input_path,
        request.source_duration_ms,
    )?;
    let config = PipelineConfig {
        source_id: request.source_id.clone(),
        chunk_ms: request.chunk_ms,
        use_quiet_cut: true,
        model_revision: request.model_revision.clone(),
    };

    transcribe_pcm_stream_with_progress(pcm_stream, &mut backend, &config, cancel, progress)
}

/// Runs the bounded chunking, padding, inference, exact sample-offset projection, and
/// artifact validation pipeline over any `PcmSource` and `AsrBackend`.
pub fn transcribe_pcm_stream<S: PcmSource, B: AsrBackend>(
    source: S,
    backend: &mut B,
    config: &PipelineConfig,
    cancel: Option<&CancelFlag>,
) -> Result<HelperArtifact, AsrError> {
    transcribe_pcm_stream_with_progress(source, backend, config, cancel, &mut |_| {})
}

/// Runs the PCM pipeline with measured chunk and decode notifications.
pub fn transcribe_pcm_stream_with_progress<S: PcmSource, B: AsrBackend>(
    source: S,
    backend: &mut B,
    config: &PipelineConfig,
    cancel: Option<&CancelFlag>,
    progress: &mut impl FnMut(PipelineProgress),
) -> Result<HelperArtifact, AsrError> {
    validate_source_id(&config.source_id)?;
    let requested_chunk_samples = chunk_ms_to_samples(config.chunk_ms)?;

    let model_info = backend.info().clone();
    if !TimestampLevel::Word.supported_by(model_info.max_timestamp_level) {
        return Err(AsrError::UnsupportedWordTimestamps(format!(
            "model '{}' does not support native word timestamps",
            model_info.model_id
        )));
    }

    let effective_chunk_ms = match model_info.max_audio_ms {
        Some(limit_ms) if limit_ms > 0 => config
            .chunk_ms
            .min(limit_ms)
            .min(model_info.family.recommended_max_audio_ms())
            .min(MAX_CHUNK_MS),
        _ => config
            .chunk_ms
            .min(model_info.family.recommended_max_audio_ms())
            .min(MAX_CHUNK_MS),
    };
    let effective_chunk_samples = ((effective_chunk_ms as usize) * (TARGET_SAMPLE_RATE as usize)
        / 1_000)
        .clamp(1, requested_chunk_samples);

    let mut chunker =
        PcmChunker::new(source, effective_chunk_samples)?.with_quiet_cut(config.use_quiet_cut);
    let mut projector = TimelineProjector::new();
    let mut transcript = Vec::new();
    let mut chunks_processed = 0_u64;
    let mut detected_language: Option<String> = model_info.effective_language_hint.clone();

    let mut processed_ms = 0;
    loop {
        if let Some(flag) = cancel {
            flag.check()?;
        }
        progress(PipelineProgress {
            phase: "decode",
            processed_ms: Some(processed_ms),
            chunks_processed,
        });
        let Some(chunk) = chunker.next_chunk(cancel)? else {
            break;
        };
        if let Some(flag) = cancel {
            flag.check()?;
        }
        progress(PipelineProgress {
            phase: "transcribe",
            processed_ms: Some(processed_ms),
            chunks_processed,
        });
        let padded = pad_chunk_for_inference(&chunk.samples, model_info.trailing_silence_samples);
        let raw = backend.transcribe_chunk(&padded, cancel)?;

        if detected_language.is_none()
            && let Some(lang) = raw
                .language
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            detected_language = Some(lang.to_owned());
        }

        let spans = projector.project_chunk(chunk.start_sample, chunk.samples.len(), &raw)?;
        transcript.extend(spans);
        chunks_processed += 1;
        processed_ms = samples_to_ms_floor(chunk.start_sample + chunk.samples.len() as u64);
        progress(PipelineProgress {
            phase: "transcribe",
            processed_ms: Some(processed_ms),
            chunks_processed,
        });
    }

    let total_samples = chunker.finish()?;
    let source_duration_ms = samples_to_ms_ceil(total_samples);
    progress(PipelineProgress {
        phase: "finalize",
        processed_ms: Some(source_duration_ms),
        chunks_processed,
    });

    let provenance = Provenance {
        model_id: model_info.model_id,
        revision: config.model_revision.clone(),
        runtime: model_info.runtime,
        language: detected_language,
        timestamp_granularity: TimestampLevel::Word.as_str().to_owned(),
        generation_parameters: json!({
            "model_family": model_info.family.as_str(),
            "gguf_architecture": model_info.gguf_architecture,
            "gguf_variant": model_info.gguf_variant,
            "device": model_info.device,
            "sample_rate_hz": TARGET_SAMPLE_RATE,
            "chunk_max_ms": config.chunk_ms,
            "effective_chunk_max_ms": effective_chunk_ms,
            "source_duration_ms": source_duration_ms,
            "total_samples_16k": total_samples,
            "chunks_processed": chunks_processed,
            "requested_timestamp_level": TimestampLevel::Word.as_str(),
            "native_max_timestamp_kind": model_info.max_timestamp_level.as_str(),
            "model_file_bytes": model_info.model_file_bytes,
        }),
    };

    let artifact = HelperArtifact {
        format_version: HELPER_FORMAT_VERSION,
        kind: TRANSCRIPT_ARTIFACT_KIND.to_owned(),
        source_id: config.source_id.clone(),
        data: TranscriptArtifactData {
            spans: transcript,
            provenance,
        },
    };

    validate_artifact(&artifact, source_duration_ms)?;
    Ok(artifact)
}

/// Validates and writes a `HelperArtifact` to `output_path` atomically.
pub fn run_and_write(
    request: &TranscribeRequest,
    output_path: &Path,
    cancel: Option<&CancelFlag>,
) -> Result<HelperArtifact, AsrError> {
    run_and_write_with_progress(request, output_path, cancel, &mut |_| {})
}

/// Transcribes and writes an artifact while reporting helper progress.
pub fn run_and_write_with_progress(
    request: &TranscribeRequest,
    output_path: &Path,
    cancel: Option<&CancelFlag>,
    progress: &mut impl FnMut(PipelineProgress),
) -> Result<HelperArtifact, AsrError> {
    let artifact = transcribe_media_with_progress(request, cancel, progress)?;
    write_artifact_atomic(output_path, &artifact)?;
    Ok(artifact)
}

fn validate_source_id(source_id: &str) -> Result<(), AsrError> {
    if source_id.trim().is_empty() {
        return Err(AsrError::InvalidArgument(
            "source_id must not be empty".to_owned(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockBackend {
        info: LoadedModelInfo,
        responses: Vec<RawChunkTranscript>,
        seen_chunk_lens: Vec<usize>,
        cancel_after_chunk: Option<usize>,
        cancel_handle: Option<CancelFlag>,
    }

    impl AsrBackend for MockBackend {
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
            let idx = self.seen_chunk_lens.len();
            self.seen_chunk_lens.push(samples.len());
            if self.cancel_after_chunk == Some(idx)
                && let Some(flag) = &self.cancel_handle
            {
                flag.cancel();
            }
            Ok(self.responses.get(idx).cloned().unwrap_or_default())
        }
    }

    fn mock_info(family: ModelFamily, variant: &str) -> LoadedModelInfo {
        LoadedModelInfo {
            model_id: derive_model_id(family, family.expected_gguf_architecture(), variant),
            family,
            gguf_architecture: family.expected_gguf_architecture().to_owned(),
            gguf_variant: variant.to_owned(),
            runtime: "transcribe-cpp/0.6.0 (cpu)".to_owned(),
            device: "Mock CPU".to_owned(),
            native_sample_rate: TARGET_SAMPLE_RATE,
            max_timestamp_level: TimestampLevel::Word,
            max_audio_ms: Some(30_000),
            supports_language_detect: true,
            effective_language_hint: None,
            trailing_silence_samples: trailing_silence_samples_for_variant(family, variant),
            model_file_bytes: Some(123_456),
        }
    }

    #[test]
    fn pipeline_produces_valid_helper_artifact_with_exact_offsets_and_clamping() {
        // 30.5 seconds at 16 kHz = 488,000 samples -> 2 fixed chunks:
        // chunk 0: 0..480,000 (0..30,000 ms)
        // chunk 1: 480,000..488,000 (30,000..30,500 ms, padded to 24,000 + 6,400 = 30,400)
        let pcm = vec![0.1_f32; 488_000];
        let mut backend = MockBackend {
            info: mock_info(ModelFamily::Parakeet, "unified-en-0.6b"),
            responses: vec![
                RawChunkTranscript {
                    text: "hello cliptit".to_owned(),
                    language: Some("en".to_owned()),
                    timestamp_level: TimestampLevel::Word,
                    segments: vec![RawSegment {
                        t0_ms: 120,
                        t1_ms: 1_240,
                        first_word: 0,
                        n_words: 2,
                        text: "hello cliptit".to_owned(),
                    }],
                    words: vec![
                        RawWord {
                            t0_ms: 120,
                            t1_ms: 560,
                            seg_index: 0,
                            text: "hello".to_owned(),
                        },
                        RawWord {
                            t0_ms: 600,
                            t1_ms: 1_240,
                            seg_index: 0,
                            text: "cliptit".to_owned(),
                        },
                    ],
                },
                RawChunkTranscript {
                    text: "done".to_owned(),
                    language: Some("en".to_owned()),
                    timestamp_level: TimestampLevel::Word,
                    segments: vec![RawSegment {
                        t0_ms: 40,
                        t1_ms: 1_800, // overshoots 500 ms real chunk because of padding
                        first_word: 0,
                        n_words: 1,
                        text: "done".to_owned(),
                    }],
                    words: vec![RawWord {
                        t0_ms: 40,
                        t1_ms: 1_800,
                        seg_index: 0,
                        text: "done".to_owned(),
                    }],
                },
            ],
            seen_chunk_lens: Vec::new(),
            cancel_after_chunk: None,
            cancel_handle: None,
        };

        let config = PipelineConfig {
            source_id: "project-source-1".to_owned(),
            chunk_ms: 30_000,
            use_quiet_cut: false,
            model_revision: Some("7e948f21".to_owned()),
        };

        let mut progress = Vec::new();
        let artifact = transcribe_pcm_stream_with_progress(
            SlicePcmSource::new(&pcm),
            &mut backend,
            &config,
            None,
            &mut |update| progress.push(update),
        )
        .unwrap();

        assert_eq!(progress[0].phase, "decode");
        assert_eq!(progress[0].processed_ms, Some(0));
        let completed: Vec<_> = progress
            .iter()
            .filter(|p| p.phase == "transcribe")
            .map(|p| (p.processed_ms, p.chunks_processed))
            .collect();
        assert_eq!(
            completed,
            vec![
                (Some(0), 0),
                (Some(30_000), 1),
                (Some(30_000), 1),
                (Some(30_500), 2)
            ]
        );
        assert_eq!(progress.last().unwrap().phase, "finalize");
        assert_eq!(progress.last().unwrap().processed_ms, Some(30_500));

        // Unified English appended 6,400 samples on both chunks, and padded short chunk 1 to 24,000 + 6,400.
        assert_eq!(backend.seen_chunk_lens, vec![486_400, 30_400]);

        // Verify exact wire JSON structure expected by cliptit-core.
        let value = serde_json::to_value(&artifact).unwrap();
        assert_eq!(value["format_version"], 1);
        assert_eq!(value["kind"], "transcript");
        assert_eq!(value["source_id"], "project-source-1");
        assert_eq!(
            value["data"]["provenance"]["model_id"],
            "parakeet-unified-en-0.6b"
        );
        assert_eq!(value["data"]["provenance"]["revision"], "7e948f21");
        assert_eq!(value["data"]["provenance"]["timestamp_granularity"], "word");
        assert_eq!(value["data"]["provenance"]["language"], "en");
        assert_eq!(
            value["data"]["provenance"]["generation_parameters"]["source_duration_ms"],
            30_500
        );

        let spans = &artifact.data.spans;
        assert_eq!(spans.len(), 2);
        assert!(value["data"]["spans"].is_array());
        assert_eq!(spans[0].id, "seg-000001");
        assert_eq!(spans[0].start_ms, 120);
        assert_eq!(spans[0].end_ms, 1_240);
        assert_eq!(spans[1].id, "seg-000002");
        assert_eq!(spans[1].start_ms, 30_040);
        assert_eq!(spans[1].end_ms, 30_500);
        assert_eq!(spans[1].words[0].start_ms, 30_040);
        assert_eq!(spans[1].words[0].end_ms, 30_500);

        // Verify atomic write round-trip.
        let temp_dir =
            std::env::temp_dir().join(format!("cliptit-asr-artifact-test-{}", std::process::id()));
        let out_path = temp_dir.join("transcript.json");
        write_artifact_atomic(&out_path, &artifact).unwrap();
        let disk_text = std::fs::read_to_string(&out_path).unwrap();
        let decoded: HelperArtifact = serde_json::from_str(&disk_text).unwrap();
        assert_eq!(decoded, artifact);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn pipeline_stops_promptly_on_cancellation() {
        let pcm = vec![0.1_f32; 960_000]; // 60 s -> 2 chunks
        let cancel = CancelFlag::new();
        let mut backend = MockBackend {
            info: mock_info(
                ModelFamily::CohereTranscribe2Nano,
                "cohere-transcribe-2.0-nano",
            ),
            responses: vec![RawChunkTranscript::default(), RawChunkTranscript::default()],
            seen_chunk_lens: Vec::new(),
            cancel_after_chunk: Some(0),
            cancel_handle: Some(cancel.clone()),
        };

        let config = PipelineConfig {
            source_id: "src-cancel".to_owned(),
            chunk_ms: 30_000,
            use_quiet_cut: false,
            model_revision: None,
        };

        let err = transcribe_pcm_stream(
            SlicePcmSource::new(&pcm),
            &mut backend,
            &config,
            Some(&cancel),
        )
        .unwrap_err();
        assert!(matches!(err, AsrError::Cancelled));
        assert_eq!(backend.seen_chunk_lens.len(), 1);
    }

    #[test]
    fn pipeline_rejects_segment_only_backend_without_fabricating_words() {
        let pcm = vec![0.1_f32; 16_000];
        let mut info = mock_info(ModelFamily::CohereTranscribe2, "cohere-transcribe-2.0");
        info.max_timestamp_level = TimestampLevel::Segment;
        let mut backend = MockBackend {
            info,
            responses: vec![RawChunkTranscript::default()],
            seen_chunk_lens: Vec::new(),
            cancel_after_chunk: None,
            cancel_handle: None,
        };
        let config = PipelineConfig {
            source_id: "src-seg".to_owned(),
            chunk_ms: 30_000,
            use_quiet_cut: false,
            model_revision: None,
        };

        let err = transcribe_pcm_stream(SlicePcmSource::new(&pcm), &mut backend, &config, None)
            .unwrap_err();
        assert!(matches!(err, AsrError::UnsupportedWordTimestamps(_)));
    }
}
