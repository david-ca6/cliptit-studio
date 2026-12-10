use crate::AsrError;
use serde_json::Value;
use std::{
    path::Path,
    process::{Command, Stdio},
};

/// The player's source clock starts at the container origin, not the first audio packet.
pub(crate) struct MediaTiming {
    pub origin_seconds: f64,
    pub duration_ms: u64,
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_str()
        .and_then(|value| value.parse().ok())
        .or_else(|| value.as_f64())
        .filter(|value| value.is_finite())
}

pub(crate) fn probe(ffmpeg: &str, input: &Path) -> Result<MediaTiming, AsrError> {
    let ffmpeg_path = Path::new(ffmpeg);
    let ffprobe = ffmpeg_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(|parent| {
            parent.join(if cfg!(windows) {
                "ffprobe.exe"
            } else {
                "ffprobe"
            })
        })
        .unwrap_or_else(|| {
            if cfg!(windows) {
                "ffprobe.exe".into()
            } else {
                "ffprobe".into()
            }
        });
    let output = Command::new(&ffprobe)
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file,pipe",
            "-show_entries",
            "format=format_name,start_time,duration:stream=codec_type,start_time,duration",
            "-of",
            "json",
        ])
        .arg(input)
        .stdin(Stdio::null())
        .output()
        .map_err(|source| AsrError::Io {
            context: format!("run {} to align the source timeline", ffprobe.display()),
            source,
        })?;
    if !output.status.success() {
        return Err(AsrError::InvalidArgument(format!(
            "ffprobe could not read source timing: {}",
            String::from_utf8_lossy(&output.stderr[..output.stderr.len().min(4096)])
        )));
    }
    let value: Value = serde_json::from_slice(&output.stdout)?;
    let streams = value["streams"]
        .as_array()
        .ok_or_else(|| AsrError::InvalidArgument("ffprobe returned no media streams".into()))?;
    if !streams.iter().any(|stream| stream["codec_type"] == "audio") {
        return Err(AsrError::InvalidArgument(
            "source has no audio stream".into(),
        ));
    }
    let origin = number(&value["format"]["start_time"])
        .or_else(|| {
            streams
                .iter()
                .filter_map(|stream| number(&stream["start_time"]))
                .min_by(f64::total_cmp)
        })
        .unwrap_or(0.0);
    let matroska = value["format"]["format_name"].as_str().is_some_and(|name| {
        name.split(',')
            .any(|name| matches!(name, "matroska" | "webm"))
    });
    let duration = number(&value["format"]["duration"])
        .map(|duration| {
            if matroska {
                duration - origin
            } else {
                duration
            }
        })
        .or_else(|| {
            streams
                .iter()
                .filter_map(|stream| {
                    Some(
                        number(&stream["start_time"]).unwrap_or(origin)
                            + number(&stream["duration"])?
                            - origin,
                    )
                })
                .max_by(f64::total_cmp)
        });
    let duration = duration
        .filter(|duration| *duration > 0.0 && *duration < (u64::MAX / 16_000) as f64)
        .ok_or_else(|| AsrError::InvalidArgument("source duration is missing or invalid".into()))?;
    Ok(MediaTiming {
        origin_seconds: origin,
        duration_ms: (duration * 1000.0).round() as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FfmpegPcmStream, PcmSource};

    #[test]
    fn decode_preserves_audio_gaps_and_normalizes_shifted_containers() {
        if Command::new("ffmpeg")
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_err()
        {
            return;
        }
        let root =
            std::env::temp_dir().join(format!("cliptit-native-offset-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        for suffix in ["mp4", "ts", "webm"] {
            for shift in [0, 5] {
                let source = root.join(format!("offset-{shift}.{suffix}"));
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
                        "color=c=black:s=16x16:r=10:d=4",
                        "-itsoffset",
                        "1",
                        "-f",
                        "lavfi",
                        "-i",
                        "sine=frequency=440:sample_rate=16000:duration=2",
                        "-map",
                        "0:v",
                        "-map",
                        "1:a",
                        "-c:v",
                        if suffix == "webm" {
                            "libvpx-vp9"
                        } else {
                            "libx264"
                        },
                        "-c:a",
                        if suffix == "webm" { "libopus" } else { "aac" },
                        "-output_ts_offset",
                    ])
                    .arg(shift.to_string())
                    .arg(&source)
                    .status()
                    .unwrap();
                assert!(status.success());
                let mut stream = FfmpegPcmStream::spawn("ffmpeg", &source).unwrap();
                let mut pcm = Vec::new();
                while stream.read_samples(&mut pcm, 16_000, None).unwrap() > 0 {}
                stream.finish().unwrap();
                assert_eq!(pcm.len(), 64_000, "{suffix}, shift {shift}");
                assert!(pcm[..14_400].iter().all(|sample| sample.abs() < 0.0001));
                assert!(pcm[51_200..].iter().all(|sample| sample.abs() < 0.0001));
                let rms = (pcm[17_600..46_400]
                    .iter()
                    .map(|sample| sample * sample)
                    .sum::<f32>()
                    / 28_800.0)
                    .sqrt();
                assert!(rms > 0.05, "audio must remain at source second 1 through 3");
            }
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
