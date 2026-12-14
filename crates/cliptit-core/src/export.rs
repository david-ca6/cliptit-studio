//! Snapshot the open sequence, then render it outside the engine lock.
use crate::{
    BoundedCommandOutcome as Outcome, CoreError, Engine, ErrorCode, HelperOperation, Job,
    JobStatus, Keyframe, Parameter, Segment, Sequence, model::random_id, run_bounded_command,
};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

impl Engine {
    pub(crate) fn export_timeline(
        &self,
        path: String,
        expected_version: Option<u64>,
    ) -> Result<Value, CoreError> {
        let dest = std::path::absolute(path)?;
        if !dest
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
            || dest.try_exists()?
            || !dest.parent().is_some_and(Path::is_dir)
        {
            return Err(CoreError::validation(
                "Choose a new .mp4 file in an existing folder",
            ));
        }
        let id = random_id()?;
        let cancel = Arc::new(AtomicBool::new(false));
        let (seq, src, dirs) = {
            let mut s = self.lock();
            if expected_version
                .is_some_and(|v| s.editor.as_ref().map(|e| e.status.version) != Some(v))
            {
                return Err(CoreError::new(
                    ErrorCode::Conflict,
                    "The open clip changed. Reopen Export MP4 and try again.",
                ));
            }
            if s.jobs_shutdown
                || s.install_active
                || s.jobs.iter().any(|j| {
                    j.operation == HelperOperation::ExportTimeline && s.controls.contains_key(&j.id)
                })
            {
                return Err(CoreError::new(
                    ErrorCode::Conflict,
                    "Cannot start an export while shutting down, installing tools or exporting",
                ));
            }
            let seq = s
                .active_sequence()
                .filter(|x| x.duration_ms() > 0)
                .ok_or_else(|| CoreError::validation("Open a nonempty timeline first"))?
                .clone();
            let src = s
                .project
                .media_path
                .as_ref()
                .ok_or_else(|| CoreError::validation("Export requires local video"))?;
            let src = PathBuf::from(src);
            let source_id = s.project.id.clone();
            s.controls.insert(id.clone(), cancel.clone());
            s.jobs.push(Job {
                id: id.clone(),
                source_id,
                operation: HelperOperation::ExportTimeline,
                status: JobStatus::Running,
                started_at_ms: crate::jobs::now_ms(),
                finished_at_ms: None,
                diagnostics: String::new(),
                progress: None,
                chat_result: None,
                error: None,
                artifact_path: None,
                result_source: None,
            });
            s.revision = s.revision.wrapping_add(1);
            (seq, src, s.helper_config.search_dirs.clone())
        };
        let engine = self.clone();
        let job = id.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("timeline-export".into())
            .spawn(move || {
                let result = fs::canonicalize(src)
                    .map_err(CoreError::from)
                    .and_then(|src| render(&seq, &src, &dest, &dirs, &cancel));
                let status = if result.is_ok() {
                    JobStatus::Succeeded
                } else if cancel.load(Ordering::Acquire) {
                    JobStatus::Cancelled
                } else {
                    JobStatus::Failed
                };
                let output = result
                    .as_ref()
                    .ok()
                    .map(|_| dest.to_string_lossy().into_owned());
                engine.finish_job(&job, status, String::new(), result.err(), output);
            })
        {
            let err = CoreError::from(e);
            self.finish_job(
                &id,
                JobStatus::Failed,
                String::new(),
                Some(err.clone()),
                None,
            );
            return Err(err);
        }
        Ok(json!({"job_id":id}))
    }
}

fn fail(msg: impl Into<String>) -> CoreError {
    CoreError::new(ErrorCode::JobFailed, msg)
}
fn run(cmd: Command, cancel: &AtomicBool) -> Result<Vec<u8>, CoreError> {
    match run_bounded_command(
        cmd,
        Duration::from_secs(86400),
        Duration::from_millis(50),
        65536,
        4096,
        &|| cancel.load(Ordering::Acquire),
    ) {
        Outcome::Completed {
            status,
            stdout,
            stderr,
        } => {
            if status.success() {
                Ok(stdout)
            } else {
                Err(fail(format!(
                    "Export failed: {}",
                    String::from_utf8_lossy(&stderr)
                )))
            }
        }
        Outcome::SpawnError(e) => Err(e.into()),
        Outcome::Cancelled => Err(fail("Export cancelled")),
        Outcome::TimedOut => Err(fail("Export timed out")),
    }
}

// Balanced branches keep the expression depth logarithmic even with 1000 keys.
fn curve(keys: &[Keyframe], time: &str) -> String {
    if keys.len() == 1 {
        return keys[0].value.to_string();
    }
    if let [a, b] = keys {
        return format!(
            "({}+({}-{})*clip(({}-{})/{},0,1))",
            a.value,
            b.value,
            a.value,
            time,
            a.offset_ms,
            b.offset_ms - a.offset_ms
        );
    }
    let mid = keys.len() / 2;
    format!(
        "if(lt({time},{}),{},{})",
        keys[mid].offset_ms,
        curve(&keys[..=mid], time),
        curve(&keys[mid..], time)
    )
}
fn expr(x: &Segment, p: Parameter, time: &str) -> String {
    if x.keys(p).is_empty() {
        x.value(p, 0).to_string()
    } else {
        curve(x.keys(p), time)
    }
}
fn seconds(ms: u64) -> String {
    format!("{}.{:03}", ms / 1000, ms % 1000)
}
const LIMIT: usize = 24;

enum Audio<'a> {
    Silent,
    Source,
    Mixed(&'a [PathBuf]),
}

fn gain_filter(i: usize, x: &Segment, level: f32, preroll: u64) -> String {
    let volume = expr(x, Parameter::Volume, "(t*1000)");
    let delay = x.at_ms;
    let next = i + 1;
    let skip = preroll * 48;
    let end = skip + x.duration_ms() * 48;
    format!(
        "[{i}:a:0]aresample=48000:async=1:first_pts=0,atrim=start_sample={skip}:end_sample={end},asetpts=PTS-{skip},volume='{level}*{volume}':eval=frame,adelay={delay}:all=1[a{next}]"
    )
}

fn graph(
    seq: &Sequence,
    cmd: &mut Command,
    src: &Path,
    w: u64,
    h: u64,
    audio: Audio,
    duration_ms: u64,
) -> String {
    let (ow, oh) = if seq.vertical { (1080, 1920) } else { (w, h) };
    let duration = seconds(duration_ms);
    let mut filters = vec![
        format!("color=black:s={ow}x{oh}:r=30:d={duration}[v0]"),
        format!("anullsrc=r=48000:cl=stereo:d={duration}[a0]"),
    ];
    let mut layers: Vec<_> = seq.segments.iter().collect();
    layers.sort_by_key(|x| x.track);
    let mut mix = String::from("[a0]");
    for (i, x) in layers.into_iter().enumerate() {
        let next = i + 1;
        let start = seconds(x.at_ms);
        let end = seconds(x.timeline_end_ms());
        // Very short edits can lie entirely between two source frames.
        // Decode the preceding picture so the sampler can hold it at the tick.
        let preroll = if x.duration_ms() < 100 {
            x.start_ms.min(1000)
        } else {
            0
        };
        cmd.args([
            "-threads",
            "1",
            "-ss",
            &seconds(x.start_ms - preroll),
            "-t",
            &seconds(x.duration_ms() + preroll),
            "-i",
        ])
        .arg(src);
        // Select the last frame available at each output tick. A layer that
        // starts between ticks has already advanced by phase/30 ms at tick 0.
        let first = (x.at_ms * 30).div_ceil(1000);
        let phase = first * 1000 - x.at_ms * 30;
        let clock = format!("((on*1000+{phase})/30)");
        let zoom = expr(x, Parameter::Zoom, &clock);
        let shift = phase + preroll * 30;
        let mut video = format!(
            "[{i}:v:0]settb=1/30000,setpts=PTS-{shift},fps=30:start_time=0:round=up,scale={w}:{h},setsar=1"
        );
        // Each non-gap input must contribute a picture. Report the first
        // decoded frame on the worker's bounded stdout pipe.
        video += &format!(
            ",metadata=mode=add:key=cliptit:value={i}:enable='eq(n,0)',metadata=mode=print:key=cliptit:file=-:enable='eq(n,0)'"
        );
        if zoom != "1" {
            let cx = expr(x, Parameter::CenterX, &clock);
            let cy = expr(x, Parameter::CenterY, &clock);
            video += &format!(
                ",zoompan=z='{zoom}':x='(iw-iw/zoom)*{cx}':y='(ih-ih/zoom)*{cy}':d=1:s={w}x{h}:fps=30"
            );
        }
        // Using the same normalized offset in both crops gives the same
        // total displacement as the single scaled rectangle in the monitor.
        if seq.vertical {
            let clock = format!("((n*1000+{phase})/30)");
            let xpan = expr(x, Parameter::CenterX, &clock);
            let ypan = expr(x, Parameter::CenterY, &clock);
            video += &format!(
                ",crop=w='min(iw,ih*9/16)':h='min(ih,iw*16/9)':x='(iw-ow)*{xpan}':y='(ih-oh)*{ypan}',scale=1080:1920,setsar=1"
            );
        }
        filters.push(format!("{video},setpts=PTS-STARTPTS+{first}[layer{i}]"));
        filters.push(format!(
            "[v{i}][layer{i}]overlay=eof_action=repeat:enable='gte(t,{start})*lt(t,{end})'[v{next}]"
        ));
        if matches!(audio, Audio::Source) {
            filters.push(gain_filter(i, x, seq.levels[x.track], preroll));
            mix += &format!("[a{next}]");
        }
    }
    let count = match audio {
        Audio::Source => seq.segments.len() + 1,
        Audio::Silent => 1,
        Audio::Mixed(files) => {
            for (i, path) in files.iter().enumerate() {
                cmd.arg("-i").arg(path);
                mix += &format!("[{}:a:0]", seq.segments.len() + i);
            }
            files.len() + 1
        }
    };
    filters.push(format!(
        "{mix}amix=inputs={count}:duration=first:normalize=0[audio]"
    ));
    filters.join(";\n")
}
fn timestamp(ms: u64) -> String {
    format!(
        "{:02}:{:02}:{:02},{:03}",
        ms / 3600000,
        ms / 60000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}
struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn render(
    seq: &Sequence,
    src: &Path,
    dest: &Path,
    dirs: &[PathBuf],
    cancel: &AtomicBool,
) -> Result<(), CoreError> {
    let program = |name: &str| {
        crate::install::find_program(name, dirs)
            .map(Command::new)
            .ok_or_else(|| fail(format!("Install {name} to export video")))
    };
    let mut probe = program("ffprobe")?;
    probe
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,width,height,sample_aspect_ratio:stream_side_data=rotation:stream_tags=rotate",
            "-of",
            "json",
        ])
        .arg(src);
    let info: Value = serde_json::from_slice(&run(probe, cancel)?)?;
    let streams = info["streams"]
        .as_array()
        .ok_or_else(|| fail("No media streams"))?;
    let video = streams
        .iter()
        .find(|s| s["codec_type"] == "video")
        .ok_or_else(|| fail("No video stream"))?;
    let audio = streams.iter().any(|s| s["codec_type"] == "audio");
    let mut w = video["width"].as_u64().unwrap_or(0) & !1;
    let mut h = video["height"].as_u64().unwrap_or(0) & !1;
    if w == 0 || h == 0 {
        return Err(fail("Invalid source dimensions"));
    }
    // Convert anamorphic video to square pixels before rotation and framing.
    if let Some((num, den)) = video["sample_aspect_ratio"]
        .as_str()
        .and_then(|s| s.split_once(':'))
        && let (Ok(n), Ok(d)) = (num.parse::<u64>(), den.parse::<u64>())
        && n > 0
        && d > 0
    {
        w = ((w as f64 * n as f64 / d as f64 / 2.).round() as u64).saturating_mul(2);
        if w == 0 || w > 65536 {
            return Err(fail("Invalid video display width"));
        }
    }
    let rotation = video["side_data_list"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|data| data["rotation"].as_i64())
        .or_else(|| video["tags"]["rotate"].as_str()?.parse().ok())
        .unwrap_or(0);
    if rotation % 180 != 0 {
        std::mem::swap(&mut w, &mut h);
    }
    let dir = dest
        .parent()
        .unwrap()
        .join(format!(".cliptit-{}", random_id()?));
    fs::create_dir(&dir)?;
    let scratch = Scratch(dir);
    let temp = scratch.0.join("render.mp4");
    let ffmpeg = || -> Result<Command, CoreError> {
        let mut cmd = program("ffmpeg")?;
        cmd.args(["-v", "error", "-nostdin", "-n"]);
        Ok(cmd)
    };
    let mut cmd = ffmpeg()?;
    let cuts = batch_boundaries(seq);
    let direct = seq.segments.len() <= LIMIT;
    let source_audio = || if audio { Audio::Source } else { Audio::Silent };
    let mut text = String::new();
    let mut cue = 0;
    for c in &seq.subtitles.cues {
        let lines = c
            .text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if !lines.is_empty() {
            cue += 1;
            text += &format!(
                "{cue}\n{} --> {}\n{}\n\n",
                timestamp(c.start_ms),
                timestamp(c.end_ms),
                lines
            );
        }
    }
    let captions = !text.is_empty();
    let add_captions = |cmd: &mut Command| -> Result<(), CoreError> {
        if captions {
            let file = scratch.0.join("captions.srt");
            fs::write(&file, &text)?;
            cmd.args(["-f", "srt", "-i"]).arg(file);
        }
        Ok(())
    };
    let subtitle_input = if direct {
        let filters = graph(seq, &mut cmd, src, w, h, source_audio(), seq.duration_ms());
        add_captions(&mut cmd)?;
        configure_graph(&mut cmd, &scratch.0, filters, seq.segments.len(), cancel)?;
        seq.segments.len()
    } else {
        let mut list = String::new();
        for (index, window) in cuts.windows(2).enumerate() {
            let duration = window[1] - window[0];
            let mut part = seq.extract(window[0], window[1])?;
            let mut chunk = ffmpeg()?;
            let mut stems = Vec::new();
            let sound = if part.segments.len() > LIMIT {
                // In 100 ms, three tracks contain at most 300 nonempty
                // segments but only nine pictures can cover a 30 fps tick.
                // Mix all audio in groups of 24, leaving at most 13 stems
                // plus nine video inputs for the final pass.
                debug_assert!(duration <= 100);
                if audio {
                    for (i, group) in part.segments.chunks(LIMIT).enumerate() {
                        let file = scratch.0.join(format!("mix{i}.wav"));
                        mix_group(ffmpeg()?, src, &part, group, duration, cancel, &file)?;
                        stems.push(file);
                    }
                }
                part.segments.retain(covers_tick);
                debug_assert!(part.segments.len() + stems.len() <= LIMIT);
                Audio::Mixed(&stems)
            } else {
                source_audio()
            };
            let filters = graph(&part, &mut chunk, src, w, h, sound, duration);
            configure_graph(&mut chunk, &scratch.0, filters, part.segments.len(), cancel)?;
            let name = format!("part{index}.mkv");
            chunk
                .args(["-c:a", "pcm_s16le", "-t", &seconds(duration)])
                .arg(scratch.0.join(&name));
            verify_pictures(&part, &run(chunk, cancel)?)?;
            for file in stems {
                fs::remove_file(file)?;
            }
            list += &format!("file '{name}'\nduration {}\n", seconds(duration));
        }
        let manifest = scratch.0.join("parts.txt");
        fs::write(&manifest, list)?;
        cmd.args(["-f", "concat", "-i"]).arg(manifest);
        add_captions(&mut cmd)?;
        cmd.args(["-map", "0:v", "-map", "0:a", "-c:v", "copy"]);
        1
    };
    if captions {
        cmd.args(["-map", &format!("{subtitle_input}:s"), "-c:s", "mov_text"]);
    }
    cmd.args([
        "-c:a",
        "aac",
        "-movflags",
        "+faststart",
        "-t",
        &seconds(seq.duration_ms()),
    ])
    .arg(&temp);
    let decoded = run(cmd, cancel)?;
    if direct {
        verify_pictures(seq, &decoded)?;
    }
    if cancel.load(Ordering::Acquire) {
        return Err(fail("Export cancelled"));
    }
    publish(&temp, dest, cancel)
}

// Mix one group as floating-point PCM so the next pass can combine
// groups without clipping intermediate sums or adding codec delay.
fn mix_group(
    mut pass: Command,
    src: &Path,
    seq: &Sequence,
    group: &[Segment],
    duration: u64,
    cancel: &AtomicBool,
    file: &Path,
) -> Result<(), CoreError> {
    let dir = file.parent().expect("scratch file has a parent");
    let mut filters = vec![format!(
        "anullsrc=r=48000:cl=stereo:d={}[a0]",
        seconds(duration)
    )];
    let mut mix = String::from("[a0]");
    for (j, x) in group.iter().enumerate() {
        pass.args([
            "-vn",
            "-ss",
            &seconds(x.start_ms),
            "-t",
            &seconds(x.duration_ms()),
            "-i",
        ])
        .arg(src);
        filters.push(gain_filter(j, x, seq.levels[x.track], 0));
        mix += &format!("[a{}]", j + 1);
    }
    filters.push(format!(
        "{mix}amix=inputs={}:duration=first:normalize=0[audio]",
        group.len() + 1
    ));
    set_filters(&mut pass, dir, filters.join(";"), cancel)?;
    pass.args(["-map", "[audio]", "-c:a", "pcm_f32le"])
        .arg(file);
    run(pass, cancel)?;
    Ok(())
}

fn configure_graph(
    cmd: &mut Command,
    dir: &Path,
    filters: String,
    inputs: usize,
    cancel: &AtomicBool,
) -> Result<(), CoreError> {
    set_filters(cmd, dir, filters, cancel)?;
    cmd.args([
        "-map",
        &format!("[v{inputs}]"),
        "-map",
        "[audio]",
        "-c:v",
        "libx264",
        "-pix_fmt",
        "yuv420p",
    ]);
    Ok(())
}

fn set_filters(
    cmd: &mut Command,
    dir: &Path,
    filters: String,
    cancel: &AtomicBool,
) -> Result<(), CoreError> {
    if filters.len() < 24000 {
        cmd.arg("-filter_complex").arg(filters);
    } else {
        // Use a file to stay below OS argument limits. Older builds use a
        // separate script option that was removed in FFmpeg 9.
        let file = dir.join("graph.txt");
        fs::write(&file, filters)?;
        let mut version = Command::new(cmd.get_program());
        version.arg("-version");
        let info = run(version, cancel)?;
        let legacy = String::from_utf8_lossy(&info)
            .split_whitespace()
            .nth(2)
            .and_then(|s| {
                s.trim_start_matches('n')
                    .split('.')
                    .next()?
                    .parse::<u32>()
                    .ok()
            })
            .is_some_and(|v| v < 7);
        cmd.arg(if legacy {
            "-filter_complex_script"
        } else {
            "-/filter_complex"
        })
        .arg(file);
    }
    Ok(())
}

fn publish(temp: &Path, dest: &Path, cancel: &AtomicBool) -> Result<(), CoreError> {
    if fs::hard_link(temp, dest).is_ok() {
        return Ok(());
    }
    // Some external drives cannot link files. Reserve the destination
    // exclusively so another export can never be overwritten.
    use std::io::{Read, Write};
    let mut src = fs::File::open(temp)?;
    let mut out = fs::File::create_new(dest)?;
    let result = (|| {
        let mut buf = vec![0; 1024 * 1024];
        loop {
            if cancel.load(Ordering::Acquire) {
                return Err(fail("Export cancelled"));
            }
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])?;
        }
        out.sync_all()?;
        Ok(())
    })();
    drop(out);
    if result.is_err() {
        let _ = fs::remove_file(dest);
    }
    result
}

fn covers_tick(x: &Segment) -> bool {
    (x.at_ms * 30).div_ceil(1000) * 1000 < x.timeline_end_ms() * 30
}

fn verify_pictures(seq: &Sequence, output: &[u8]) -> Result<(), CoreError> {
    let mut layers: Vec<_> = seq.segments.iter().collect();
    layers.sort_by_key(|x| x.track);
    let decoded: std::collections::HashSet<usize> = String::from_utf8_lossy(output)
        .lines()
        .filter_map(|l| l.strip_prefix("cliptit=")?.parse().ok())
        .collect();
    for (i, x) in layers.iter().enumerate() {
        if covers_tick(x) && !decoded.contains(&i) {
            return Err(fail(format!(
                "No video decoded for source range {} to {} ms. Check the recording.",
                x.start_ms, x.end_ms
            )));
        }
    }
    Ok(())
}

// Split at multiples of 100 ms (3 frames, 4800 samples), including
// carry-over segments in each batch's decoder budget.
fn batch_boundaries(seq: &Sequence) -> Vec<u64> {
    let mut spans: Vec<_> = seq
        .segments
        .iter()
        .map(|x| (x.at_ms, x.timeline_end_ms()))
        .collect();
    spans.sort_unstable();
    let mut cuts = vec![0];
    let mut ends = Vec::new();
    let mut boundary = 0;
    for (start, end) in spans {
        if start >= boundary && ends.len() >= LIMIT {
            let at = start / 100 * 100;
            ends.retain(|&e| e > at);
            if at > boundary {
                cuts.push(at);
            }
            boundary = at;
            if ends.len() >= LIMIT {
                // No room for another input even in one 100 ms window.
                // Isolate that window for the audio and video passes.
                boundary = (at + 100).min(seq.duration_ms());
                cuts.push(boundary);
                ends.retain(|&e| e > boundary);
            }
        }
        if end > boundary {
            ends.push(end);
        }
    }
    if boundary < seq.duration_ms() {
        cuts.push(seq.duration_ms());
    }
    cuts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoder_budget_counts_carry_over_and_isolates_dense_windows() {
        let mut seq = Sequence::new(0, 5000).unwrap();
        for i in 0..50 {
            seq.apply(
                crate::EditAction::Insert {
                    track: 1,
                    at_ms: i * 100,
                    start_ms: 0,
                    end_ms: 100,
                },
                5000,
            )
            .unwrap();
        }
        let cuts = batch_boundaries(&seq);
        for pair in cuts.windows(2) {
            assert!(seq.extract(pair[0], pair[1]).unwrap().segments.len() <= 24);
        }
        let mut dense = Sequence::new(0, 1).unwrap();
        for i in 1..100 {
            dense
                .apply(
                    crate::EditAction::Insert {
                        track: 0,
                        at_ms: i,
                        start_ms: 0,
                        end_ms: 1,
                    },
                    1000,
                )
                .unwrap();
        }
        assert_eq!(batch_boundaries(&dense), vec![0, 100]);
    }
}
