//! Lifecycle checks for the shared setup check.
#![cfg(unix)]

use cliptit_core::{Engine, HelperConfig, Project};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

// Starts a background descendant that holds the report pipes, then hangs.
const HANGING_DOCTOR: &str = "d=$(dirname \"$0\")\nsleep 30 &\necho $! > \"$d/child.pid\"\necho $$ > \"$d/helper.pid\"\n: > \"$d/ready\"\nsleep 30\n";

struct TestDir(PathBuf);
impl TestDir {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("cliptit-setup-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}
impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn engine(dir: &TestDir) -> Engine {
    let script = dir.0.join("doctor.sh");
    fs::write(&script, HANGING_DOCTOR).unwrap();
    Engine::new(Project::default()).with_helper_config(HelperConfig {
        python_program: "/bin/sh".into(),
        script_path: script,
        native_asr_program: dir.0.join("missing-native-asr"),
        ..HelperConfig::default()
    })
}

fn wait_for(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !path.exists() {
        assert!(Instant::now() < deadline, "{path:?} missing");
        thread::sleep(Duration::from_millis(10));
    }
}

fn alive(pid: &str) -> bool {
    std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", pid])
        .output()
        .is_ok_and(|output| {
            let stat = String::from_utf8_lossy(&output.stdout);
            output.status.success() && !stat.trim().is_empty() && !stat.trim().starts_with('Z')
        })
}

fn assert_group_stopped(dir: &TestDir) {
    let deadline = Instant::now() + Duration::from_secs(3);
    for name in ["helper.pid", "child.pid"] {
        let pid = fs::read_to_string(dir.0.join(name)).unwrap();
        while alive(pid.trim()) {
            assert!(Instant::now() < deadline, "{name} is still running");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Run a hanging check on a worker, stop it with `stop`, and return the result.
fn stop_running_check(
    dir: &TestDir,
    stop: impl FnOnce(&Engine, &AtomicBool),
) -> (String, Duration) {
    let engine = engine(dir);
    let cancel = Arc::new(AtomicBool::new(false));
    let worker = {
        let (engine, cancel) = (engine.clone(), cancel.clone());
        thread::spawn(move || engine.check_setup_cancellable(&cancel))
    };
    wait_for(&dir.0.join("ready"));
    let started = Instant::now();
    stop(&engine, &cancel);
    let error = worker.join().unwrap().unwrap_err().to_string();
    (error, started.elapsed())
}

#[test]
fn cancelled_setup_check_stops_its_helper_group_quickly() {
    let dir = TestDir::new("cancel");
    let (error, elapsed) =
        stop_running_check(&dir, |_, cancel| cancel.store(true, Ordering::Release));
    assert!(error.contains("cancelled"), "{error}");
    assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
    assert_group_stopped(&dir);
}

#[test]
fn engine_shutdown_stops_a_running_setup_check_and_refuses_new_ones() {
    let dir = TestDir::new("shutdown");
    let (error, elapsed) = stop_running_check(&dir, |engine, _| {
        assert!(engine.shutdown_jobs());
    });
    assert!(error.contains("cancelled"), "{error}");
    assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
    assert_group_stopped(&dir);

    let engine = engine(&dir);
    assert!(engine.shutdown_jobs());
    fs::remove_file(dir.0.join("ready")).unwrap();
    assert!(engine.check_setup().is_err());
    assert!(
        !dir.0.join("ready").exists(),
        "no helper may start after shutdown"
    );
}
