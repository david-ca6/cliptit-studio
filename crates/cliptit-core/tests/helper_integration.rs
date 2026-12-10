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
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let job = engine
            .status()
            .jobs
            .into_iter()
            .find(|job| job.id == id)
            .unwrap();
        if !matches!(job.status, JobStatus::Queued | JobStatus::Running) {
            assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
            return;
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
