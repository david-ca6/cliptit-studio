//! Frame steps on real variable frame rate media through the shared command path.

use cliptit_core::{Engine, FrameStepTiming, HelperConfig, Project, Transport};
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

fn ffmpeg_ready() -> bool {
    ["ffmpeg", "ffprobe"].iter().all(|program| {
        Command::new(program)
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    })
}

fn has_encoder(name: &str) -> bool {
    Command::new("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .output()
        .is_ok_and(|output| String::from_utf8_lossy(&output.stdout).contains(name))
}

fn temp_dir(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("cliptit-frame-steps-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Write a video whose frame `N` has the presentation time `pts_seconds(N)`.
/// `rate` sets the nominal rate and encoder time base.
fn fixture(
    dir: &Path,
    name: &str,
    rate: u32,
    frames: u32,
    pts_seconds: &str,
    codec: &str,
) -> PathBuf {
    let path = dir.join(name);
    let status = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc=size=64x64:rate={rate}"),
            "-frames:v",
            &frames.to_string(),
            "-vf",
            &format!("setpts='({pts_seconds})/TB'"),
            "-fps_mode",
            "passthrough",
            "-c:v",
            codec,
        ])
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success(), "ffmpeg could not write {name}");
    path
}

/// Frames at 0, 500, 533.3, and 1000 ms. The nominal rate is 30 fps.
fn short_vfr(dir: &Path, codec: &str) -> PathBuf {
    fixture(
        dir,
        &format!("short-{codec}.mp4"),
        30,
        4,
        "if(eq(N\\,0)\\,0\\,if(eq(N\\,1)\\,0.5\\,if(eq(N\\,2)\\,16/30\\,1)))",
        codec,
    )
}

/// Test oracle: the first integer millisecond of every video frame, read
/// separately from the engine. The fixtures start at source time 0.
fn frame_times(path: &Path) -> Vec<u64> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=time_base:packet=pts",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let (num, den) = value["streams"][0]["time_base"]
        .as_str()
        .unwrap()
        .split_once('/')
        .map(|(num, den)| (num.parse::<u64>().unwrap(), den.parse::<u64>().unwrap()))
        .unwrap();
    let mut frames = value["packets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|packet| (packet["pts"].as_u64().unwrap() * num * 1_000).div_ceil(den))
        .collect::<Vec<_>>();
    frames.sort_unstable();
    frames
}

fn engine_with(path: &Path, duration_ms: u64) -> Engine {
    let engine = Engine::new(Project::default());
    import(&engine, path, duration_ms);
    engine
}

fn import(engine: &Engine, path: &Path, duration_ms: u64) {
    engine
        .execute_json(json!({
            "command": "import_media",
            "path": path.to_string_lossy(),
            "duration_ms": duration_ms,
            "discard_unsaved": true,
        }))
        .unwrap();
}

fn settle(engine: &Engine) -> Transport {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let transport = engine.status().transport;
        if transport.frame_step_pending == 0 {
            return transport;
        }
        assert!(Instant::now() < deadline, "frame step never finished");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn step(engine: &Engine, frames: i64) -> u64 {
    engine
        .execute_json(json!({"command":"step_frames","frames":frames}))
        .unwrap();
    let transport = settle(engine);
    assert!(!transport.playing);
    assert_eq!(transport.frame_step_timing, Some(FrameStepTiming::Decoded));
    transport.position_ms
}

fn seek(engine: &Engine, position_ms: u64) {
    engine
        .execute_json(json!({"command":"seek","position_ms":position_ms}))
        .unwrap();
}

fn check_short(engine: &Engine) {
    // Nominal 30 fps would land on 34 ms, which still shows the frame at 0.
    assert_eq!(step(engine, 1), 500);
    assert_eq!(step(engine, 1), 534);
    assert_eq!(step(engine, 1), 1_000);
    // End of file keeps the last frame.
    assert_eq!(step(engine, 1), 1_000);
    assert_eq!(step(engine, -1), 534);
    assert_eq!(step(engine, -1), 500);
    assert_eq!(step(engine, -1), 0);
    assert_eq!(step(engine, -1), 0);
    assert_eq!(step(engine, 2), 534);
    assert_eq!(step(engine, -2), 0);
    // Between frames, the frame on screen is the current one.
    seek(engine, 700);
    assert_eq!(step(engine, -1), 500);
    seek(engine, 700);
    assert_eq!(step(engine, 1), 1_000);
    seek(engine, 250);
    assert_eq!(step(engine, 1), 500);
    seek(engine, 520);
    assert_eq!(step(engine, -1), 0);
}

#[test]
fn steps_move_between_actual_frames_of_variable_frame_rate_media() {
    if !ffmpeg_ready() {
        eprintln!("skipped: ffmpeg and ffprobe are not installed");
        return;
    }
    let dir = temp_dir("short");
    let mpeg4 = short_vfr(&dir, "mpeg4");
    assert_eq!(frame_times(&mpeg4), [0, 500, 534, 1_000]);
    check_short(&engine_with(&mpeg4, 1_033));
    // B-frames reorder packets. Presentation order still decides the steps.
    if has_encoder("libx264") {
        let h264 = short_vfr(&dir, "libx264");
        assert_eq!(frame_times(&h264), [0, 500, 534, 1_000]);
        check_short(&engine_with(&h264, 1_033));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn steps_cross_scan_windows_gaps_and_wait_for_pending_taps() {
    if !ffmpeg_ready() {
        eprintln!("skipped: ffmpeg and ffprobe are not installed");
        return;
    }
    let dir = temp_dir("long");
    // 100 frames at 25 fps (0 to 3960 ms), a 3 s gap, then 60 frames at about
    // 30 fps from 7000 ms. The encoder rounds times to its 1/150 s grid.
    let path = fixture(
        &dir,
        "long.mp4",
        150,
        160,
        "if(lt(N\\,100)\\,N*0.04\\,7+(N-100)/30)",
        "mpeg4",
    );
    let f = frame_times(&path);
    assert_eq!(f.len(), 160);
    assert_eq!((f[0], f[99], f[100]), (0, 3_960, 7_000));
    let engine = engine_with(&path, 9_000);

    seek(&engine, 3_960);
    assert_eq!(step(&engine, 1), 7_000);
    assert_eq!(step(&engine, -1), 3_960);
    assert_eq!(step(&engine, -99), 0);
    // A long step reads several bounded windows.
    assert_eq!(step(&engine, 159), f[159]);
    assert_eq!(step(&engine, -60), f[99]);
    // Every forward and backward step in the 30 fps part lands on the next frame.
    seek(&engine, f[100]);
    for &frame in &f[101..] {
        assert_eq!(step(&engine, 1), frame);
    }
    for &frame in f[100..159].iter().rev() {
        assert_eq!(step(&engine, -1), frame);
    }

    // A new engine has no cached frame times, so each step below waits for a scan.
    let pending_step = |position_ms: u64, frames: &[i64]| {
        let engine = engine_with(&path, 9_000);
        seek(&engine, position_ms);
        for frames in frames {
            engine
                .execute_json(json!({"command":"step_frames","frames":frames}))
                .unwrap();
        }
        let transport = engine.status().transport;
        assert_eq!(transport.frame_step_pending, frames.iter().sum::<i64>());
        assert_eq!(transport.position_ms, position_ms);
        engine
    };

    // Taps during a scan add up from the same frame.
    let engine = pending_step(f[145], &[1, 1, -1, 1]);
    let transport = settle(&engine);
    assert_eq!(transport.position_ms, f[147]);
    assert!(!transport.playing);

    // A seek cancels a waiting step. The late scan result moves nothing.
    let engine = pending_step(1_000, &[1]);
    seek(&engine, 2_000);
    assert_eq!(settle(&engine).position_ms, 2_000);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(engine.status().transport.position_ms, 2_000);
    assert_eq!(step(&engine, 1), 2_040);

    // Play cancels a waiting step too.
    let engine = pending_step(6_000, &[1]);
    engine.execute_json(json!({"command":"play"})).unwrap();
    let transport = engine.status().transport;
    assert_eq!(transport.frame_step_pending, 0);
    assert!(transport.playing);
    engine.execute_json(json!({"command":"pause"})).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(engine.status().transport.position_ms < 7_000);

    // A source switch fences the old scan. The new source uses its own frames.
    let engine = pending_step(8_000, &[-1]);
    let short = short_vfr(&dir, "mpeg4");
    import(&engine, &short, 1_033);
    let transport = settle(&engine);
    assert_eq!(transport.position_ms, 0);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(engine.status().transport.position_ms, 0);
    assert_eq!(step(&engine, 1), 500);
    assert_eq!(step(&engine, 1), 534);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn media_steps_report_nominal_timing_without_ffprobe() {
    let dir = temp_dir("nominal");
    let path = dir.join("not-probed.mp4");
    std::fs::write(&path, b"not media").unwrap();
    let engine = Engine::new(Project::default()).with_helper_config(HelperConfig {
        search_dirs: Vec::new(),
        ..HelperConfig::default()
    });
    import(&engine, &path, 1_033);
    engine
        .execute_json(json!({"command":"step_frames","frames":1}))
        .unwrap();
    let transport = engine.status().transport;
    assert_eq!(transport.frame_step_pending, 0);
    assert_eq!(transport.position_ms, 34);
    assert_eq!(transport.frame_step_timing, Some(FrameStepTiming::Nominal));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reordered_b_frames_behind_the_window_end_are_read_before_a_step() {
    if !ffmpeg_ready() || !has_encoder("libx264") {
        eprintln!("skipped: ffmpeg, ffprobe, or libx264 is not installed");
        return;
    }
    let dir = temp_dir("bframes");
    // One frame per second, one keyframe, three B-frames between references.
    // Decode order lags presentation order by several seconds, so a packet
    // after the window end arrives before frames inside the window.
    let path = dir.join("bframes.mp4");
    let status = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=64x64:rate=1",
            "-frames:v",
            "20",
            "-c:v",
            "libx264",
            "-g",
            "100",
            "-bf",
            "3",
            "-x264-params",
            "b-adapt=0:scenecut=0",
        ])
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success());
    let f = frame_times(&path);
    assert_eq!(f, (0..20).map(|n| n * 1_000).collect::<Vec<_>>());
    // A fresh engine has no cached frames, so every step reads a new window.
    for n in 1..20 {
        let engine = engine_with(&path, 20_000);
        seek(&engine, f[n]);
        assert_eq!(step(&engine, -1), f[n - 1], "step back from {}", f[n]);
        let engine = engine_with(&path, 20_000);
        seek(&engine, f[n - 1]);
        assert_eq!(step(&engine, 1), f[n], "step forward from {}", f[n - 1]);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_file_replaced_at_the_same_path_drops_cached_frame_times() {
    if !ffmpeg_ready() {
        eprintln!("skipped: ffmpeg and ffprobe are not installed");
        return;
    }
    let dir = temp_dir("replaced");
    let path = short_vfr(&dir, "mpeg4");
    assert_eq!(frame_times(&path), [0, 500, 534, 1_000]);
    let engine = engine_with(&path, 1_033);
    assert_eq!(step(&engine, 1), 500);
    assert_eq!(step(&engine, 1), 534);
    assert_eq!(step(&engine, 1), 1_000);
    // Overwrite the same file with other frame times. The path, duration,
    // and project stay the same.
    let replaced = fixture(
        &dir,
        "short-mpeg4.mp4",
        30,
        4,
        "if(eq(N\\,0)\\,0\\,if(eq(N\\,1)\\,7/30\\,if(eq(N\\,2)\\,22/30\\,1)))",
        "mpeg4",
    );
    assert_eq!(replaced, path);
    assert_eq!(frame_times(&path), [0, 234, 734, 1_000]);
    seek(&engine, 0);
    assert_eq!(step(&engine, 1), 234);
    assert_eq!(step(&engine, 1), 734);
    assert_eq!(step(&engine, -1), 234);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A step that cancels out while a later scan runs leaves no delayed move.
#[cfg(unix)]
#[test]
fn opposite_taps_during_a_later_scan_settle_on_the_anchor_at_once() {
    use std::os::unix::fs::PermissionsExt;
    if !ffmpeg_ready() {
        eprintln!("skipped: ffmpeg and ffprobe are not installed");
        return;
    }
    let real = std::env::var_os("PATH")
        .and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|dir| dir.join("ffprobe"))
                .find(|path| path.is_file())
        })
        .unwrap();
    let dir = temp_dir("cancel");
    let path = fixture(
        &dir,
        "long.mp4",
        150,
        160,
        "if(lt(N\\,100)\\,N*0.04\\,7+(N-100)/30)",
        "mpeg4",
    );
    let f = frame_times(&path);
    // This ffprobe stand-in delays every scan that starts after source time
    // zero by two seconds and marks when that delay begins.
    let helpers = dir.join("helpers");
    std::fs::create_dir_all(&helpers).unwrap();
    let marker = dir.join("slow-scan-started");
    let wrapper = helpers.join("ffprobe");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\ncase \" $* \" in\n  *\" -read_intervals \"[1-9]*) : > '{}'; sleep 2 ;;\nesac\nexec '{}' \"$@\"\n",
            marker.display(),
            real.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let engine = Engine::new(Project::default()).with_helper_config(HelperConfig {
        search_dirs: vec![helpers],
        ..HelperConfig::default()
    });
    import(&engine, &path, 9_000);

    // The first scan finds 99 of the 100 frames. The last one needs a second,
    // slow scan past the gap. The playhead stays at zero until then.
    engine
        .execute_json(json!({"command":"step_frames","frames":100}))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !marker.exists() {
        assert!(Instant::now() < deadline, "the second scan never started");
        std::thread::sleep(Duration::from_millis(5));
    }
    let transport = engine.status().transport;
    assert_eq!(transport.frame_step_pending, 1);
    assert_eq!(transport.position_ms, 0);

    // The opposite tap leaves the 99 frames found so far. The engine shows
    // that frame now and keeps no waiting step.
    engine
        .execute_json(json!({"command":"step_frames","frames":-1}))
        .unwrap();
    let transport = engine.status().transport;
    assert_eq!(transport.frame_step_pending, 0);
    assert_eq!(transport.position_ms, f[99]);
    assert_eq!(transport.frame_step_timing, Some(FrameStepTiming::Decoded));
    let revision = transport.seek_revision;

    // The slow scan finishes later and moves nothing.
    std::thread::sleep(Duration::from_millis(2_500));
    let transport = engine.status().transport;
    assert_eq!(transport.frame_step_pending, 0);
    assert_eq!(transport.position_ms, f[99]);
    assert_eq!(transport.seek_revision, revision);
    // Its frame times stay cached for the next step.
    assert_eq!(step(&engine, 1), f[100]);
    let _ = std::fs::remove_dir_all(&dir);
}
