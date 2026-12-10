use std::io::{self, Read};
use std::path::Path;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::thread::{self, JoinHandle};

use crate::{AsrError, CancelFlag};

/// Canonical sample rate expected by Parakeet and Cohere Transcribe 2 / Nano GGUF models.
pub const TARGET_SAMPLE_RATE: u32 = 16_000;
/// Minimum configurable chunk length in milliseconds.
pub const MIN_CHUNK_MS: u64 = 1_000;
/// Maximum allowed chunk length in milliseconds (bounded <= 30 s).
pub const MAX_CHUNK_MS: u64 = 30_000;
/// Maximum allowed chunk length in 16 kHz samples (30 s * 16,000 Hz).
pub const MAX_CHUNK_SAMPLES: usize =
    (MAX_CHUNK_MS as usize) * (TARGET_SAMPLE_RATE as usize) / 1_000;
/// Minimum padded audio duration (1,500 ms = 24,000 samples at 16 kHz), matching HEX.
pub const MINIMUM_INFERENCE_SAMPLES: usize = 24_000;

/// 100 ms at 16 kHz: energy window for quiet-point chunk cutting (adapted from HEX).
const QUIET_SPAN_SAMPLES: usize = 1_600;
/// 5 s at 16 kHz: lookback window at the tail of each chunk (adapted from HEX).
const QUIET_SEARCH_SAMPLES: usize = 5 * TARGET_SAMPLE_RATE as usize;
/// Maximum stderr bytes retained from ffmpeg diagnostics.
const MAX_STDERR_BYTES: usize = 64 * 1024;
/// Read buffer size in bytes (64 KiB = 16,384 f32 samples).
const PCM_READ_BUFFER_BYTES: usize = 64 * 1024;

/// A contiguous chunk of 16 kHz mono PCM anchored by its exact cumulative sample offset.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioChunk {
    /// Exact 0-based 16 kHz sample index of `samples[0]` in the decoded source stream.
    pub start_sample: u64,
    /// Mono 16 kHz PCM samples in little-endian `f32`.
    pub samples: Vec<f32>,
}

/// Streaming 16 kHz mono PCM source abstraction (implemented by `FfmpegPcmStream` and test sources).
pub trait PcmSource {
    /// Appends up to `max_samples` into `out` and returns how many samples were appended.
    /// Returning `Ok(0)` signals clean end-of-stream.
    fn read_samples(
        &mut self,
        out: &mut Vec<f32>,
        max_samples: usize,
        cancel: Option<&CancelFlag>,
    ) -> Result<usize, AsrError>;

    /// Finalizes the stream and surfaces any decoder exit failure.
    fn finish(self) -> Result<(), AsrError>;
}

/// Decodes arbitrary media files to streaming 16 kHz mono `f32le` PCM via an external `ffmpeg`
/// subprocess using explicit argument arrays (never a shell).
///
/// Dropping `FfmpegPcmStream` before `finish()` immediately kills and reaps the `ffmpeg` child
/// process so errors, panics, and cancellations never orphan child processes.
pub struct FfmpegPcmStream {
    child: Option<Child>,
    stdout: Option<ChildStdout>,
    stderr_thread: Option<JoinHandle<String>>,
    byte_buf: Vec<u8>,
    leftover: [u8; 4],
    leftover_len: usize,
    finished: bool,
}

impl FfmpegPcmStream {
    /// Builds the exact `ffmpeg` argument array for 16 kHz mono `f32le` PCM decode.
    pub fn build_command(ffmpeg_program: &str, input_path: &Path) -> Command {
        Self::command_with_filter(
            ffmpeg_program,
            input_path,
            "aresample=16000:async=1:first_pts=0:min_hard_comp=0",
        )
    }

    fn command_with_filter(ffmpeg_program: &str, input_path: &Path, filter: &str) -> Command {
        let mut command = Command::new(ffmpeg_program);
        command
            .args([
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-protocol_whitelist",
                "file,pipe",
                "-copyts",
                "-i",
            ])
            .arg(input_path)
            .args(["-map", "0:a:0", "-af", filter])
            .args([
                "-vn",
                "-sn",
                "-dn",
                "-ac",
                "1",
                "-ar",
                "16000",
                "-f",
                "f32le",
                "-acodec",
                "pcm_f32le",
                "pipe:1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    /// Spawns `ffmpeg` to decode `input_path` into 16 kHz mono `f32le` PCM.
    pub fn spawn(ffmpeg_program: &str, input_path: &Path) -> Result<Self, AsrError> {
        Self::spawn_with_duration(ffmpeg_program, input_path, None)
    }

    /// Decode on an explicit editor clock, or use the probed container length.
    pub fn spawn_with_duration(
        ffmpeg_program: &str,
        input_path: &Path,
        source_duration_ms: Option<u64>,
    ) -> Result<Self, AsrError> {
        if !input_path.is_file() {
            return Err(AsrError::InputNotFound(input_path.to_path_buf()));
        }
        let timing = crate::media_timing::probe(ffmpeg_program, input_path)?;
        let duration_ms = source_duration_ms.unwrap_or(timing.duration_ms);
        if duration_ms == 0 || duration_ms > i64::MAX as u64 / 16 {
            return Err(AsrError::InvalidArgument(
                "source duration must be positive and fit the 16 kHz sample clock".into(),
            ));
        }
        let filter = format!(
            "asetpts=PTS-({:.9})/TB,aresample=16000:async=1:first_pts=0:min_hard_comp=0,apad,atrim=end_sample={}",
            timing.origin_seconds,
            duration_ms * 16
        );
        let mut child = Self::command_with_filter(ffmpeg_program, input_path, &filter)
            .spawn()
            .map_err(|source| AsrError::FfmpegSpawn {
                program: ffmpeg_program.to_owned(),
                source,
            })?;

        let stdout = child.stdout.take().ok_or_else(|| AsrError::Io {
            context: "capture ffmpeg stdout pipe".to_owned(),
            source: io::Error::other("ffmpeg stdout pipe was unavailable"),
        })?;
        let stderr = child.stderr.take();
        let stderr_thread = stderr.map(|mut pipe| {
            thread::spawn(move || {
                let mut collected = Vec::new();
                let mut buf = [0_u8; 4096];
                let mut truncated = false;
                loop {
                    match pipe.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let remaining = MAX_STDERR_BYTES.saturating_sub(collected.len());
                            if remaining > 0 {
                                collected.extend_from_slice(&buf[..n.min(remaining)]);
                            }
                            if n > remaining {
                                truncated = true;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let mut text = String::from_utf8_lossy(&collected).trim().to_owned();
                if truncated {
                    text.push_str(" [stderr truncated]");
                }
                text
            })
        });

        Ok(Self {
            child: Some(child),
            stdout: Some(stdout),
            stderr_thread,
            byte_buf: vec![0_u8; PCM_READ_BUFFER_BYTES],
            leftover: [0_u8; 4],
            leftover_len: 0,
            finished: false,
        })
    }

    fn terminate_child(&mut self) {
        self.stdout.take();
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }

    fn join_stderr(&mut self) -> String {
        self.stderr_thread
            .take()
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default()
    }
}

impl Drop for FfmpegPcmStream {
    fn drop(&mut self) {
        if !self.finished {
            self.terminate_child();
        }
    }
}

impl PcmSource for FfmpegPcmStream {
    fn read_samples(
        &mut self,
        out: &mut Vec<f32>,
        max_samples: usize,
        cancel: Option<&CancelFlag>,
    ) -> Result<usize, AsrError> {
        if let Some(flag) = cancel {
            flag.check()?;
        }
        if max_samples == 0 {
            return Ok(0);
        }
        let Some(stdout) = self.stdout.as_mut() else {
            return Ok(0);
        };

        let want_bytes = max_samples
            .saturating_mul(4)
            .saturating_sub(self.leftover_len)
            .min(self.byte_buf.len())
            .max(4 - self.leftover_len);

        let n = loop {
            if let Some(flag) = cancel {
                flag.check()?;
            }
            match stdout.read(&mut self.byte_buf[..want_bytes]) {
                Ok(count) => break count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(source) => {
                    return Err(AsrError::Io {
                        context: "read f32le PCM from ffmpeg stdout".to_owned(),
                        source,
                    });
                }
            }
        };

        if n == 0 {
            if self.leftover_len != 0 {
                return Err(AsrError::TruncatedPcmStream {
                    trailing_bytes: self.leftover_len,
                });
            }
            return Ok(0);
        }

        let mut slice = &self.byte_buf[..n];
        let mut emitted = 0_usize;

        if self.leftover_len > 0 {
            let need = 4 - self.leftover_len;
            let take = need.min(slice.len());
            self.leftover[self.leftover_len..self.leftover_len + take]
                .copy_from_slice(&slice[..take]);
            self.leftover_len += take;
            slice = &slice[take..];
            if self.leftover_len == 4 {
                out.push(sanitize_sample(f32::from_le_bytes(self.leftover)));
                self.leftover_len = 0;
                emitted += 1;
            }
        }

        let (chunks, rem) = slice.as_chunks::<4>();
        out.reserve(chunks.len());
        for &bytes in chunks {
            let sample = f32::from_le_bytes(bytes);
            out.push(sanitize_sample(sample));
            emitted += 1;
        }
        if !rem.is_empty() {
            self.leftover[..rem.len()].copy_from_slice(rem);
            self.leftover_len = rem.len();
        }

        Ok(emitted)
    }

    fn finish(mut self) -> Result<(), AsrError> {
        self.stdout.take();
        let status = match self.child.take() {
            Some(mut child) => child.wait().map_err(|source| AsrError::Io {
                context: "wait for ffmpeg exit status".to_owned(),
                source,
            })?,
            None => {
                self.finished = true;
                return Ok(());
            }
        };
        let stderr = self.join_stderr();
        self.finished = true;

        if !status.success() {
            let detail = if stderr.is_empty() {
                "no diagnostic output from ffmpeg".to_owned()
            } else {
                stderr
            };
            return Err(AsrError::FfmpegFailed {
                status: status.to_string(),
                stderr: detail,
            });
        }
        Ok(())
    }
}

fn sanitize_sample(sample: f32) -> f32 {
    if sample.is_finite() {
        sample.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

/// In-memory `PcmSource` useful for deterministic tests and caller-supplied PCM slices.
pub struct SlicePcmSource<'a> {
    samples: &'a [f32],
    cursor: usize,
}

impl<'a> SlicePcmSource<'a> {
    pub fn new(samples: &'a [f32]) -> Self {
        Self { samples, cursor: 0 }
    }
}

impl PcmSource for SlicePcmSource<'_> {
    fn read_samples(
        &mut self,
        out: &mut Vec<f32>,
        max_samples: usize,
        cancel: Option<&CancelFlag>,
    ) -> Result<usize, AsrError> {
        if let Some(flag) = cancel {
            flag.check()?;
        }
        let remaining = self.samples.len().saturating_sub(self.cursor);
        let take = remaining.min(max_samples);
        if take == 0 {
            return Ok(0);
        }
        out.extend_from_slice(&self.samples[self.cursor..self.cursor + take]);
        self.cursor += take;
        Ok(take)
    }

    fn finish(self) -> Result<(), AsrError> {
        Ok(())
    }
}

/// Validates requested chunk size in ms (`MIN_CHUNK_MS..=MAX_CHUNK_MS`) and converts it to
/// exact 16 kHz samples.
pub fn chunk_ms_to_samples(chunk_ms: u64) -> Result<usize, AsrError> {
    if !(MIN_CHUNK_MS..=MAX_CHUNK_MS).contains(&chunk_ms) {
        return Err(AsrError::InvalidArgument(format!(
            "chunk_ms must be between {MIN_CHUNK_MS} and {MAX_CHUNK_MS} ms (got {chunk_ms})"
        )));
    }
    let samples = (chunk_ms as usize) * (TARGET_SAMPLE_RATE as usize) / 1_000;
    Ok(samples.min(MAX_CHUNK_SAMPLES))
}

/// Streaming exact-sample-count chunker that bounds memory to one chunk window (`<= 30 s`)
/// and cuts long streams at quiet points using HEX's `quiet_cut` heuristic.
pub struct PcmChunker<S: PcmSource> {
    source: S,
    max_chunk_samples: usize,
    use_quiet_cut: bool,
    buffer: Vec<f32>,
    emitted_samples: u64,
    eof: bool,
}

impl<S: PcmSource> PcmChunker<S> {
    pub fn new(source: S, max_chunk_samples: usize) -> Result<Self, AsrError> {
        if max_chunk_samples == 0 || max_chunk_samples > MAX_CHUNK_SAMPLES {
            return Err(AsrError::InvalidArgument(format!(
                "max_chunk_samples must be in 1..={MAX_CHUNK_SAMPLES} (got {max_chunk_samples})"
            )));
        }
        Ok(Self {
            source,
            max_chunk_samples,
            use_quiet_cut: true,
            buffer: Vec::with_capacity(max_chunk_samples),
            emitted_samples: 0,
            eof: false,
        })
    }

    /// Disables quiet-cut selection so chunks split at exact `max_chunk_samples` boundaries.
    pub fn with_quiet_cut(mut self, enabled: bool) -> Self {
        self.use_quiet_cut = enabled;
        self
    }

    /// Reads the next bounded chunk anchored by its exact cumulative 16 kHz sample index.
    pub fn next_chunk(
        &mut self,
        cancel: Option<&CancelFlag>,
    ) -> Result<Option<AudioChunk>, AsrError> {
        while !self.eof && self.buffer.len() < self.max_chunk_samples {
            if let Some(flag) = cancel {
                flag.check()?;
            }
            let needed = self.max_chunk_samples - self.buffer.len();
            let read = self.source.read_samples(&mut self.buffer, needed, cancel)?;
            if read == 0 {
                self.eof = true;
            }
        }

        if self.buffer.is_empty() {
            return Ok(None);
        }

        let start_sample = self.emitted_samples;
        let samples = if (self.buffer.len() >= self.max_chunk_samples && !self.eof)
            || self.buffer.len() > self.max_chunk_samples
        {
            let cut = if self.use_quiet_cut {
                quiet_cut(
                    &self.buffer[..self.max_chunk_samples],
                    self.max_chunk_samples,
                )
            } else {
                self.max_chunk_samples
            };
            self.buffer.drain(..cut).collect()
        } else {
            std::mem::take(&mut self.buffer)
        };

        self.emitted_samples = self.emitted_samples.saturating_add(samples.len() as u64);

        Ok(Some(AudioChunk {
            start_sample,
            samples,
        }))
    }

    /// Total 16 kHz samples emitted so far.
    pub fn emitted_samples(&self) -> u64 {
        self.emitted_samples
    }

    /// Finalizes the underlying `PcmSource` and returns the total emitted 16 kHz sample count.
    pub fn finish(self) -> Result<u64, AsrError> {
        let total = self.emitted_samples;
        self.source.finish()?;
        Ok(total)
    }
}

/// Finds the cut point inside `samples[..max_samples]` as the midpoint of the quietest 100 ms
/// span in its last 5 seconds (or last half when shorter), adapted from HEX (`gguf_session.rs`).
/// Always returns a cut in `1..=max_samples`.
pub fn quiet_cut(samples: &[f32], max_samples: usize) -> usize {
    let max_samples = max_samples.min(samples.len()).max(1);
    if max_samples == 1 {
        return 1;
    }
    let search = QUIET_SEARCH_SAMPLES.min(max_samples / 2).max(1);
    let span = QUIET_SPAN_SAMPLES.min(search);
    let tail_start = max_samples - search;
    let quiet = tail_start + quietest_span(&samples[tail_start..max_samples], span);
    quiet.clamp(1, max_samples)
}

/// Midpoint of the quietest `span` samples in `samples`, choosing the latest span on a tie.
fn quietest_span(samples: &[f32], span: usize) -> usize {
    if samples.is_empty() {
        return 0;
    }
    let span = span.clamp(1, samples.len());
    let sample_energy = |sample: f32| {
        let value = if sample.is_finite() {
            f64::from(sample)
        } else {
            0.0
        };
        value * value
    };
    let mut energy: f64 = samples[..span].iter().copied().map(sample_energy).sum();
    let mut quietest = energy;
    let mut quietest_start = 0_usize;

    for next in 1..=samples.len() - span {
        let leaving = sample_energy(samples[next - 1]);
        let entering = sample_energy(samples[next + span - 1]);
        energy += entering - leaving;
        if energy <= quietest {
            quietest = energy;
            quietest_start = next;
        }
    }
    quietest_start + span / 2
}

/// Pads a chunk for native GGUF inference without mutating the original chunk slice:
/// enforces the 1,500 ms minimum duration and appends model-specific trailing silence
/// (e.g. 400 ms for Parakeet Unified English).
pub fn pad_chunk_for_inference(samples: &[f32], trailing_silence_samples: usize) -> Vec<f32> {
    let target_len = samples
        .len()
        .max(MINIMUM_INFERENCE_SAMPLES)
        .saturating_add(trailing_silence_samples);
    let mut padded = Vec::with_capacity(target_len);
    padded.extend_from_slice(samples);
    padded.resize(target_len, 0.0);
    padded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunker_partitions_exact_sample_counts_with_zero_overlap() {
        let total = 1_100_000_usize; // 68.75 seconds at 16 kHz
        let pcm: Vec<f32> = (0..total).map(|idx| ((idx % 100) as f32) * 0.001).collect();
        let mut chunker = PcmChunker::new(SlicePcmSource::new(&pcm), MAX_CHUNK_SAMPLES).unwrap();

        let mut reconstructed = Vec::with_capacity(total);
        let mut expected_start = 0_u64;
        let mut chunk_count = 0_usize;

        while let Some(chunk) = chunker.next_chunk(None).unwrap() {
            assert_eq!(chunk.start_sample, expected_start);
            assert!(!chunk.samples.is_empty());
            assert!(chunk.samples.len() <= MAX_CHUNK_SAMPLES);
            expected_start += chunk.samples.len() as u64;
            reconstructed.extend_from_slice(&chunk.samples);
            chunk_count += 1;
        }

        let finished_total = chunker.finish().unwrap();
        assert_eq!(finished_total, total as u64);
        assert_eq!(reconstructed, pcm);
        assert!(chunk_count >= 3);
    }

    #[test]
    fn quiet_cut_selects_quiet_gap_inside_tail_window() {
        let max_samples = 160_000_usize; // 10 s
        let mut pcm = vec![0.5_f32; max_samples];
        // Insert a 200 ms silent gap centered at 7.5 s (inside the last 5 s search region).
        let gap_start = 118_400;
        let gap_end = 121_600;
        for sample in &mut pcm[gap_start..gap_end] {
            *sample = 0.0;
        }
        let cut = quiet_cut(&pcm, max_samples);
        assert!(
            (gap_start..=gap_end).contains(&cut),
            "expected cut inside [{gap_start}, {gap_end}], got {cut}"
        );
    }

    #[test]
    fn chunk_ms_rejects_out_of_bounds_values() {
        assert!(chunk_ms_to_samples(999).is_err());
        assert!(chunk_ms_to_samples(30_001).is_err());
        assert_eq!(chunk_ms_to_samples(1_000).unwrap(), 16_000);
        assert_eq!(chunk_ms_to_samples(30_000).unwrap(), 480_000);
    }

    #[test]
    fn pad_chunk_respects_minimum_and_trailing_silence() {
        let short = vec![0.25_f32; 1_600];
        let padded = pad_chunk_for_inference(&short, 6_400);
        assert_eq!(padded.len(), MINIMUM_INFERENCE_SAMPLES + 6_400);
        assert_eq!(&padded[..1_600], &short[..]);
        assert!(padded[1_600..].iter().all(|&sample| sample == 0.0));
    }

    #[test]
    fn ffmpeg_missing_input_fails_before_spawn() {
        let err = FfmpegPcmStream::spawn(
            "ffmpeg",
            Path::new("/nonexistent/cliptit-asr-missing-input.wav"),
        )
        .err()
        .expect("missing input must fail");
        assert!(matches!(err, AsrError::InputNotFound(_)));
    }

    #[test]
    fn ffmpeg_stream_decodes_synthetic_wav_and_cleans_up_on_drop() {
        // Skip gracefully only if ffmpeg is not installed on the test host.
        if Command::new("ffmpeg")
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_err()
        {
            return;
        }

        let temp_dir =
            std::env::temp_dir().join(format!("cliptit-asr-ffmpeg-test-{}", std::process::id()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let wav_path = temp_dir.join("tone_2s.wav");

        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=2",
                "-ac",
                "2",
            ])
            .arg(&wav_path)
            .status()
            .unwrap();
        assert!(
            status.success(),
            "ffmpeg should generate synthetic test WAV"
        );

        // Full decode path verifies exact 16 kHz sample count (2 s = 32,000 samples).
        let stream = FfmpegPcmStream::spawn("ffmpeg", &wav_path).unwrap();
        let mut chunker = PcmChunker::new(stream, 16_000)
            .unwrap()
            .with_quiet_cut(false);
        let mut chunks = Vec::new();
        while let Some(chunk) = chunker.next_chunk(None).unwrap() {
            chunks.push(chunk);
        }
        let total_samples = chunker.finish().unwrap();
        assert_eq!(total_samples, 32_000);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].start_sample, 0);
        assert_eq!(chunks[1].start_sample, 16_000);

        // A caller can use an exact editor clock that differs from container
        // metadata. Both crop and pad must keep the requested sample count.
        for (duration_ms, expected_samples) in [(1_501, 24_016), (2_501, 40_016)] {
            let stream =
                FfmpegPcmStream::spawn_with_duration("ffmpeg", &wav_path, Some(duration_ms))
                    .unwrap();
            let mut chunker = PcmChunker::new(stream, 16_000)
                .unwrap()
                .with_quiet_cut(false);
            let mut decoded = Vec::new();
            while let Some(chunk) = chunker.next_chunk(None).unwrap() {
                decoded.extend(chunk.samples);
            }
            assert_eq!(chunker.finish().unwrap(), expected_samples);
            assert_eq!(decoded.len() as u64, expected_samples);
            if duration_ms > 2000 {
                assert!(decoded[32_000..].iter().all(|sample| sample.abs() < 0.0001));
            }
        }

        // Early drop path verifies Drop kills and reaps ffmpeg cleanly without hanging.
        let mut stream = FfmpegPcmStream::spawn("ffmpeg", &wav_path).unwrap();
        let mut buf = Vec::new();
        let read = stream.read_samples(&mut buf, 1024, None).unwrap();
        assert!(read > 0);
        drop(stream);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
