//! Explicit local smoke test for the real Python/ffmpeg wire protocol.
use cliptit_core::{
    Command, Engine, HelperConfig, HelperOperation, JobRequest, JobStatus, Project,
};
use std::{
    fs,
    io::Write,
    path::Path,
    thread,
    time::{Duration, Instant},
};

#[test]
#[ignore = "requires the local Python helper, ffprobe, and ffmpeg"]
fn real_probe_and_waveform_helpers_merge_source_aligned_data() {
    let root = std::env::temp_dir().join(format!("cliptit-real-helper-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let media = root.join("two seconds with spaces.wav");
    write_wave(&media);
    let engine = Engine::new(Project::default()).with_helper_config(HelperConfig {
        work_dir: root.join("jobs"),
        ..HelperConfig::default()
    });
    let mut probe = JobRequest::new(HelperOperation::ProbeMedia);
    probe.input_path = Some(media.to_string_lossy().into_owned());
    run(&engine, probe);
    assert_eq!(engine.snapshot().project.duration_ms, 2_000);
    let mut waveform = JobRequest::new(HelperOperation::Waveform);
    waveform.bucket_ms = Some(100);
    run(&engine, waveform);
    let project = engine.snapshot().project;
    assert_eq!(project.waveform.len(), 20);
    assert_eq!(project.waveform[0].start_ms, 0);
    assert_eq!(project.waveform.last().unwrap().end_ms, 2_000);
    assert!(
        project
            .waveform
            .iter()
            .all(|peak| peak.min < -0.4 && peak.max > 0.4 && peak.rms > 0.3)
    );
    project.validate().unwrap();
    for duration_ms in [1_500, 2_500] {
        engine
            .execute(Command::SaveProject {
                path: Some(
                    root.join("current.cliptit.json")
                        .to_string_lossy()
                        .into_owned(),
                ),
            })
            .unwrap();
        engine.execute_json(serde_json::json!({"command":"import_media","path":media,"duration_ms":duration_ms})).unwrap();
        let mut waveform = JobRequest::new(HelperOperation::Waveform);
        waveform.bucket_ms = Some(100);
        run(&engine, waveform);
        let project = engine.snapshot().project;
        assert_eq!(project.waveform.len() as u64, duration_ms / 100);
        assert_eq!(project.waveform.last().unwrap().end_ms, duration_ms);
        if duration_ms > 2000 {
            assert!(project.waveform[20..].iter().all(|peak| peak.rms < 0.0001));
        }
        project.validate().unwrap();
    }
    assert!(engine.shutdown_jobs());
    fs::remove_dir_all(root).unwrap();
}

fn run(engine: &Engine, request: JobRequest) {
    let id = engine.execute(Command::StartJob { request }).unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_owned();
    wait_for_job(engine, &id);
}
fn wait_for_job(engine: &Engine, id: &str) {
    let job = finished_job(engine, id);
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
}
fn finished_job(engine: &Engine, id: &str) -> cliptit_core::Job {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let job = engine
            .status()
            .jobs
            .into_iter()
            .find(|job| job.id == id)
            .unwrap();
        if !matches!(job.status, JobStatus::Queued | JobStatus::Running) {
            return job;
        }
        assert!(Instant::now() < deadline, "helper timed out");
        thread::sleep(Duration::from_millis(20));
    }
}

fn write_wave(path: &Path) {
    let samples: Vec<i16> = (0..32_000)
        .map(|index| {
            ((index as f64 * 440.0 * std::f64::consts::TAU / 16_000.0).sin() * 16_000.0) as i16
        })
        .collect();
    let data_len = samples.len() as u32 * 2;
    let mut file = fs::File::create(path).unwrap();
    file.write_all(b"RIFF").unwrap();
    file.write_all(&(data_len + 36).to_le_bytes()).unwrap();
    file.write_all(b"WAVEfmt ").unwrap();
    file.write_all(&16_u32.to_le_bytes()).unwrap();
    file.write_all(&1_u16.to_le_bytes()).unwrap();
    file.write_all(&1_u16.to_le_bytes()).unwrap();
    file.write_all(&16_000_u32.to_le_bytes()).unwrap();
    file.write_all(&32_000_u32.to_le_bytes()).unwrap();
    file.write_all(&2_u16.to_le_bytes()).unwrap();
    file.write_all(&16_u16.to_le_bytes()).unwrap();
    file.write_all(b"data").unwrap();
    file.write_all(&data_len.to_le_bytes()).unwrap();
    for sample in samples {
        file.write_all(&sample.to_le_bytes()).unwrap();
    }
}

#[test]
#[ignore = "requires ffprobe and ffmpeg with libx264"]
fn export_animated_shorts_with_audio_and_captions() {
    use serde_json::json;
    use std::process::Command as Process;
    let root = std::env::temp_dir().join(format!("cliptit export {}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let src = root.join("source.mp4");
    let dest = root.join("out.mp4");
    assert!(
        Process::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                concat!(
                    "color=red:size=320x180:rate=30,",
                    "drawbox=x=160:y=0:w=160:h=180:color=blue:t=fill,",
                    "drawbox=color=lime:t=fill:enable='gte(t,1.1)'"
                ),
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=500",
                "-t",
                "2",
                "-c:v",
                "libx264"
            ])
            .arg(&src)
            .status()
            .unwrap()
            .success()
    );
    let engine = Engine::new(Project::default());
    engine
        .execute_json(json!({"command":"import_media","path":src,"duration_ms":2000}))
        .unwrap();
    engine
        .execute_json(json!({"command":"add_marker","start_ms":100,"end_ms":1100}))
        .unwrap();
    let mut project = engine.snapshot().project;
    let marker = project.markers[0].id.clone();
    let mut seq = cliptit_core::Sequence::new(100, 1100).unwrap();
    seq.vertical = true;
    seq.subtitles.cues.push(cliptit_core::SubtitleCue {
        id: "cc".into(),
        start_ms: 100,
        end_ms: 800,
        text: "Demo caption".into(),
        words: vec![],
    });
    let base = &mut seq.segments[0];
    base.zoom_keys = vec![
        cliptit_core::Keyframe {
            offset_ms: 0,
            value: 1.,
        },
        cliptit_core::Keyframe {
            offset_ms: 1000,
            value: 2.,
        },
    ];
    base.center_x_keys = vec![
        cliptit_core::Keyframe {
            offset_ms: 0,
            value: 0.,
        },
        cliptit_core::Keyframe {
            offset_ms: 1000,
            value: 1.,
        },
    ];
    base.volume_keys = base.center_x_keys.clone();
    seq.apply(
        cliptit_core::EditAction::Insert {
            track: 2,
            at_ms: 300,
            start_ms: 1200,
            end_ms: 1500,
        },
        2000,
    )
    .unwrap();
    project.sequences.insert(marker.clone(), seq);
    let engine = Engine::new(project);
    engine
        .execute_json(json!({"command":"open_editor","marker_id":marker}))
        .unwrap();
    let export = json!({"command":"export_timeline","path":dest});
    let job = engine.execute_json(export.clone()).unwrap();
    let second = root.join("second.mp4");
    let conflict = engine
        .execute_json(json!({"command":"export_timeline","path":second}))
        .unwrap_err();
    assert_eq!(conflict.code, cliptit_core::ErrorCode::Conflict);
    assert!(!second.exists());
    wait_for_job(&engine, job["job_id"].as_str().unwrap());
    assert!(engine.execute_json(export).is_err());
    let out = Process::new("ffprobe")
        .args(["-v", "error", "-show_streams", "-of", "json"])
        .arg(&dest)
        .output()
        .unwrap();
    let data: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let streams = &data["streams"];
    assert_eq!(streams[0]["width"], 1080);
    assert_eq!(streams[0]["height"], 1920);
    assert_eq!(streams[0]["nb_frames"], "30");
    assert_eq!(streams[1]["codec_name"], "aac");
    assert_eq!(streams[2]["codec_name"], "mov_text");
    // The crop starts on red, switches to the top lane, then ends on blue.
    let frames = Process::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(&dest)
        .args([
            "-vf",
            "scale=1:1",
            "-pix_fmt",
            "rgb24",
            "-f",
            "rawvideo",
            "-",
        ])
        .output()
        .unwrap();
    assert!(frames.status.success());
    for (frame, channel) in [(0, 0), (12, 1), (28, 2)] {
        assert!(
            frames.stdout[frame * 3 + channel] > 200,
            "{:?}",
            frames.stdout
        );
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "requires ffprobe and ffmpeg with libx264"]
fn export_source_ratio_preserves_black_gaps_without_input_audio() {
    use serde_json::json;
    use std::process::Command as Process;
    let root = std::env::temp_dir().join(format!("cliptit-silent-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let src = root.join("silent.mp4");
    let dest = root.join("gap.mp4");
    assert!(
        Process::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=white:size=160x90:rate=30:duration=1",
                "-c:v",
                "libx264"
            ])
            .arg(&src)
            .status()
            .unwrap()
            .success()
    );
    let engine = Engine::new(Project::default());
    engine
        .execute_json(json!({"command":"import_media","path":src,"duration_ms":1000}))
        .unwrap();
    engine
        .execute_json(json!({"command":"add_marker","start_ms":0,"end_ms":300}))
        .unwrap();
    let id = engine.snapshot().project.markers[0].id.clone();
    engine
        .execute_json(json!({"command":"open_editor","marker_id":id}))
        .unwrap();
    engine
        .execute_json(json!({"command":"editor","action":{"op":"apply","action":{
            "op":"insert","at_ms":700,"track":0,"start_ms":300,"end_ms":600
        }}}))
        .unwrap();
    let job = engine
        .execute_json(json!({"command":"export_timeline","path":dest}))
        .unwrap();
    wait_for_job(&engine, job["job_id"].as_str().unwrap());
    let frames = Process::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(&dest)
        .args(["-pix_fmt", "gray", "-f", "rawvideo", "-"])
        .output()
        .unwrap();
    assert!(frames.status.success());
    let pixels = 160 * 90;
    assert_eq!(frames.stdout.len(), 30 * pixels);
    for frame in 0..30 {
        let value = frames.stdout[frame * pixels];
        if (9..21).contains(&frame) {
            assert!(value < 10, "gap at {frame} was {value}");
        } else {
            assert!(value > 245, "picture at {frame} was {value}");
        }
    }
    // Force multiple batches. Keep the same gap and check the joined length.
    for i in 0..24 {
        engine
            .execute_json(json!({"command":"editor","action":{"op":"apply","action":{
                "op":"insert","at_ms":1000+100*i,"track":0,"start_ms":0,"end_ms":100
            }}}))
            .unwrap();
    }
    let joined = root.join("joined.mp4");
    let job = engine
        .execute_json(json!({"command":"export_timeline","path":joined}))
        .unwrap();
    wait_for_job(&engine, job["job_id"].as_str().unwrap());
    let frames = Process::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(&joined)
        .args(["-pix_fmt", "gray", "-f", "rawvideo", "-"])
        .output()
        .unwrap();
    assert!(frames.status.success());
    assert_eq!(frames.stdout.len(), 102 * pixels);
    assert!(frames.stdout[15 * pixels] < 10);
    assert!(frames.stdout[100 * pixels] > 245);
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "requires ffprobe and ffmpeg with libx264"]
fn export_preserves_display_ratio_frame_phase_and_delayed_audio() {
    use serde_json::json;
    use std::process::Command as Process;
    let root = std::env::temp_dir().join(format!("cliptit-phase-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let src = root.join("input.mp4");
    let dest = root.join("out.mp4");
    assert!(Process::new("ffmpeg").args(["-v","error","-f","lavfi","-i",
        "color=red:s=180x120:r=30:d=1,drawbox=color=blue:t=fill:enable='gte(n,1)',setsar=8/9",
        "-itsoffset","0.4","-f","lavfi","-i","sine=duration=0.6:sample_rate=48000",
        "-c:v","libx264","-c:a","aac"]).arg(&src).status().unwrap().success());
    let engine = Engine::new(Project::default());
    // Stale project metadata lets us test a range beyond the actual video.
    engine
        .execute_json(json!({"command":"import_media","path":src,"duration_ms":3000}))
        .unwrap();
    for start in [0, 2000] {
        engine
            .execute_json(json!({"command":"add_marker","start_ms":start,"end_ms":start+1000}))
            .unwrap();
    }
    let project = engine.snapshot().project;
    engine
        .execute_json(json!({"command":"open_editor","marker_id":project.markers[0].id}))
        .unwrap();
    let id = engine.snapshot().sequence.unwrap().segments[0].id.clone();
    engine.execute_json(json!({"command":"editor","action":{"op":"apply","action":{"op":"move","track":0,"at_ms":10,"id":id}}})).unwrap();
    let version = engine.status().editor.unwrap().version;
    let job = engine
        .execute_json(json!({"command":"export_timeline","path":dest,"expected_version":version}))
        .unwrap();
    wait_for_job(&engine, job["job_id"].as_str().unwrap());
    let frames = Process::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(&dest)
        .args(["-frames:v", "3", "-pix_fmt", "rgb24", "-f", "rawvideo", "-"])
        .output()
        .unwrap();
    let stride = 160 * 120 * 3;
    assert_eq!(frames.stdout.len(), 3 * stride);
    assert!(frames.stdout[..3].iter().all(|&v| v < 10));
    assert!(frames.stdout[stride] > 200);
    assert!(frames.stdout[2 * stride + 2] > 200);
    let audio = Process::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(&dest)
        .args(["-ac", "1", "-ar", "48000", "-f", "s16le", "-"])
        .output()
        .unwrap();
    let onset = audio
        .stdout
        .as_chunks::<2>()
        .0
        .iter()
        .position(|sample| i16::from_le_bytes(*sample).unsigned_abs() > 500)
        .unwrap()
        / 48;
    assert!((370..440).contains(&onset), "onset {onset} ms");
    engine
        .execute_json(json!({"command":"open_editor","marker_id":project.markers[1].id}))
        .unwrap();
    let missing = root.join("missing.mp4");
    let stale = engine
        .execute_json(
            json!({"command":"export_timeline","path":missing,"expected_version":version}),
        )
        .unwrap_err();
    assert_eq!(stale.code, cliptit_core::ErrorCode::Conflict);
    let job = engine
        .execute_json(json!({"command":"export_timeline","path":missing}))
        .unwrap();
    assert_eq!(
        finished_job(&engine, job["job_id"].as_str().unwrap()).status,
        JobStatus::Failed
    );
    assert!(!missing.exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "requires ffprobe and ffmpeg with libx264"]
fn export_one_hundred_millisecond_cuts_preserves_picture_and_audio() {
    use serde_json::json;
    use std::process::Command as Process;
    let root = std::env::temp_dir().join(format!("cliptit-dense-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let src = root.join("input.mov");
    let dest = root.join("out.mp4");
    assert!(
        Process::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=red:s=160x90:r=30:d=1,drawbox=color=blue:t=fill:enable='gte(n,1)'",
                "-f",
                "lavfi",
                "-i",
                "sine=duration=1:sample_rate=48000:frequency=1000",
                "-c:v",
                "libx264",
                "-c:a",
                "pcm_s16le"
            ])
            .arg(&src)
            .status()
            .unwrap()
            .success()
    );
    let engine = Engine::new(Project::default());
    engine
        .execute_json(json!({"command":"import_media","path":src,"duration_ms":1000}))
        .unwrap();
    engine
        .execute_json(json!({"command":"add_marker","start_ms":0,"end_ms":100}))
        .unwrap();
    let mut project = engine.snapshot().project;
    let id = project.markers[0].id.clone();
    let mut seq = cliptit_core::Sequence::new(0, 1).unwrap();
    for i in 1..100 {
        seq.apply(
            cliptit_core::EditAction::Insert {
                track: 0,
                at_ms: i,
                start_ms: i,
                end_ms: i + 1,
            },
            1000,
        )
        .unwrap();
    }
    project.sequences.insert(id.clone(), seq);
    let engine = Engine::new(project);
    engine
        .execute_json(json!({"command":"open_editor","marker_id":id}))
        .unwrap();
    let job = engine
        .execute_json(json!({"command":"export_timeline","path":dest}))
        .unwrap();
    wait_for_job(&engine, job["job_id"].as_str().unwrap());
    let frames = Process::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(&dest)
        .args([
            "-vf",
            "scale=1:1",
            "-pix_fmt",
            "rgb24",
            "-f",
            "rawvideo",
            "-",
        ])
        .output()
        .unwrap();
    assert_eq!(frames.stdout.len(), 9);
    assert!(
        frames.stdout[0] > 200 && frames.stdout[5] > 200 && frames.stdout[8] > 200,
        "{:?}",
        frames.stdout
    );
    let audio = Process::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(&dest)
        .args(["-ac", "1", "-ar", "48000", "-f", "s16le", "-"])
        .output()
        .unwrap();
    let samples = audio.stdout.as_chunks::<2>().0;
    // Most of these cuts have no video tick. Their audio must still play.
    for ms in 1..99 {
        assert!(
            samples[ms * 48..(ms + 1) * 48]
                .iter()
                .any(|sample| i16::from_le_bytes(*sample).unsigned_abs() > 500),
            "silent at {ms} ms"
        );
    }
    fs::remove_dir_all(root).unwrap();
}
