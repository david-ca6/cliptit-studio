//! Offline installer checks. Every program here is a fake shell script, so no
//! test downloads or installs a real package.
#![cfg(unix)]

use cliptit_core::{Engine, ErrorCode, HelperConfig, Project};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const REPORT: &str = r#"{"format_version":1,"python":{"executable":"fake","version":"VERSION"},"programs":{"ffmpeg":null,"ffprobe":null},"packages":{},"features":{"replay_chat":{"ready":false,"missing":["yt_dlp"]}}}"#;

// The base interpreter answers version probes and creates a venv.
const BASE_PYTHON: &str = r#"#!/bin/sh
echo "base $*" >> "ROOT/log"
case "$1" in
  -I) echo 3.12.11 ;;
  -m) mkdir -p "$3/bin" && cp "ROOT/venv-python" "$3/bin/python" && chmod 755 "$3/bin/python" ;;
  *) exit 2 ;;
esac
"#;

// The venv interpreter answers probes, runs pip, and prints the doctor report.
const VENV_PYTHON: &str = r#"#!/bin/sh
echo "venv $*" >> "ROOT/log"
case "$1" in
  -I) echo 3.12.11 ;;
  -m)
    if [ -f "ROOT/pip-fails" ]; then echo "ERROR: No matching distribution found" >&2; exit 1; fi
    if [ -f "ROOT/pip-hangs" ]; then
      sleep 30 &
      echo $! > "ROOT/child.pid"
      echo $$ > "ROOT/helper.pid"
      : > "ROOT/ready"
      sleep 30
    fi
    echo "Successfully installed fake" ;;
  *) echo 'REPORT_312' ;;
esac
"#;

// The unsupported interpreter the user selected before installing.
const OLD_PYTHON: &str = r#"#!/bin/sh
case "$1" in
  -I) echo 3.15.0 ;;
  *) echo 'REPORT_315' ;;
esac
"#;

const UV: &str = r#"#!/bin/sh
echo "uv $*" >> "ROOT/log"
if [ "$1" = "venv" ]; then
  for last; do :; done
  mkdir -p "$last/bin" && cp "ROOT/venv-python" "$last/bin/python" && chmod 755 "$last/bin/python"
fi
"#;

const BREW: &str = r#"#!/bin/sh
echo "brew $*" >> "ROOT/log"
if [ "$2" = "ffmpeg" ]; then
  printf '#!/bin/sh\n' > "ROOT/bin/ffmpeg"; cp "ROOT/bin/ffmpeg" "ROOT/bin/ffprobe"
  chmod 755 "ROOT/bin/ffmpeg" "ROOT/bin/ffprobe"
elif [ "$2" = "python@3.12" ] && [ ! -f "ROOT/skip-python" ]; then
  cp "ROOT/base-python" "ROOT/bin/python3.12"; chmod 755 "ROOT/bin/python3.12"
fi
"#;

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "cliptit-install-test-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::create_dir_all(root.join("helpers")).unwrap();
        fs::write(root.join("helpers/pyproject.toml"), "[project]\n").unwrap();
        fs::write(root.join("helpers/cliptit_helper.py"), "").unwrap();
        let fixture = Self { root };
        fixture.script("venv-python", VENV_PYTHON);
        fixture.script("base-python", BASE_PYTHON);
        fixture.script("bin/python3", OLD_PYTHON);
        fixture
    }

    fn script(&self, name: &str, body: &str) {
        let path = self.root.join(name);
        let body = body
            .replace("REPORT_312", &REPORT.replace("VERSION", "3.12.11"))
            .replace("REPORT_315", &REPORT.replace("VERSION", "3.15.0"))
            .replace("ROOT", self.root.to_str().unwrap());
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn config(&self) -> HelperConfig {
        HelperConfig {
            python_program: self.root.join("bin/python3"),
            script_path: self.root.join("helpers/cliptit_helper.py"),
            native_asr_program: self.root.join("missing-native-asr"),
            work_dir: self.root.join("jobs"),
            managed_env_dir: self.root.join("env"),
            search_dirs: vec![self.root.join("bin")],
        }
    }

    fn engine(&self) -> Engine {
        Engine::new(Project::default()).with_helper_config(self.config())
    }

    fn log(&self) -> String {
        fs::read_to_string(self.root.join("log")).unwrap_or_default()
    }

    fn managed_python(&self) -> PathBuf {
        self.root.join("env/venv/bin/python")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn actions(value: &Value) -> Vec<String> {
    value["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| step["action"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn package_group_creates_and_selects_a_managed_python_312_environment() {
    let fixture = Fixture::new("downloads");
    fixture.script("bin/python3.12", BASE_PYTHON);
    let engine = fixture.engine();

    let before = engine.check_setup().unwrap();
    assert_eq!(before["installer"]["python_supported"], false);
    let advice = before["installer"]["recommendation"].as_str().unwrap();
    assert!(
        advice.contains("3.15.0") && advice.contains("\"python\""),
        "{advice}"
    );

    let report = engine
        .execute_json(json!({"command":"install_dependencies","feature":"downloads"}))
        .unwrap();
    assert_eq!(report["python"]["version"], "3.12.11");
    assert_eq!(report["install"]["status"], "complete");
    assert_eq!(
        actions(&report["install"]),
        ["Create Python environment", "Install downloads packages"]
    );
    assert!(
        report["installer"]["environment"]["active"]
            .as_bool()
            .unwrap()
    );
    let helpers = fs::canonicalize(fixture.root.join("helpers")).unwrap();
    let log = fixture.log();
    assert!(log.contains(&format!(
        "venv -m pip install --disable-pip-version-check --no-input {}[downloads]",
        helpers.display()
    )));

    // A later run selects the same environment without CLIPTIT_PYTHON.
    let mut config = fixture.config();
    assert!(config.apply_selected_environment());
    assert_eq!(config.python_program, fixture.managed_python());

    // Another group reuses the environment instead of recreating it.
    let report = engine.install_dependencies("yamnet").unwrap();
    assert_eq!(actions(&report["install"]), ["Install yamnet packages"]);
    assert_eq!(fixture.log().matches("-m venv").count(), 1);
    let state: Value =
        serde_json::from_slice(&fs::read(fixture.root.join("env/environment.json")).unwrap())
            .unwrap();
    assert_eq!(state["features"], json!(["downloads", "yamnet"]));
}

#[test]
fn symlinked_python_is_resolved_before_creating_the_environment() {
    let fixture = Fixture::new("symlinked-python");
    fs::create_dir_all(fixture.root.join("real")).unwrap();
    let resolved = fs::canonicalize(fixture.root.join("real"))
        .unwrap()
        .join("python3.12");
    fixture.script(
        "real/python3.12",
        &BASE_PYTHON.replace(
            "  -m) mkdir",
            &format!("  -m) [ \"$0\" = \"{}\" ] || {{ echo 'cannot locate standard library for ensurepip' >&2; exit 1; }}; mkdir", resolved.display()),
        ),
    );
    std::os::unix::fs::symlink(
        fixture.root.join("real/python3.12"),
        fixture.root.join("bin/python3.12"),
    )
    .unwrap();
    let report = fixture.engine().install_dependencies("python").unwrap();
    assert_eq!(report["install"]["status"], "complete");
    assert_eq!(report["python"]["version"], "3.12.11");
    let config = fixture.config();
    let mut bare_config = config.clone();
    bare_config.python_program = "python3.12".into();
    fs::remove_dir_all(fixture.root.join("env")).unwrap();
    let engine = Engine::new(Project::default()).with_helper_config(bare_config);
    assert_eq!(
        engine.install_dependencies("python").unwrap()["install"]["status"],
        "complete"
    );
}

#[test]
fn version_family_directory_link_is_kept_for_environment_creation() {
    let fixture = Fixture::new("version-family");
    fs::create_dir_all(fixture.root.join("versions/3.12.11/bin")).unwrap();
    fs::create_dir_all(
        fixture
            .root
            .join("versions/3.12.11/lib/python3.12/encodings"),
    )
    .unwrap();
    fixture.script("versions/3.12.11/bin/python3.12", BASE_PYTHON);
    std::os::unix::fs::symlink("3.12.11", fixture.root.join("versions/3.12")).unwrap();
    std::os::unix::fs::symlink(
        "../versions/3.12/bin/python3.12",
        fixture.root.join("bin/python3.12"),
    )
    .unwrap();
    let report = fixture.engine().install_dependencies("python").unwrap();
    let program = report["install"]["steps"][0]["program"].as_str().unwrap();
    assert!(
        program.contains("versions/3.12/bin/python3.12"),
        "{program}"
    );
    assert!(!program.contains("versions/3.12.11"), "{program}");
}

#[test]
fn cancelled_creation_repairs_missing_pip_in_place_on_retry() {
    let fixture = Fixture::new("cancel-create");
    fixture.script(
        "venv-python",
        &VENV_PYTHON.replace(
            "  -I) echo 3.12.11 ;;",
            r#"  -I)
    case "$3" in
      pip) [ -f "ROOT/pip-ready" ] || { echo 'No module named pip' >&2; exit 1; }; echo 'pip 25.0.1' ;;
      ensurepip) : > "ROOT/pip-ready" ;;
      *) echo 3.12.11 ;;
    esac ;;
"#,
        ),
    );
    fixture.script(
        "bin/python3.12",
        &BASE_PYTHON.replace(
            " ;;\n  *) exit 2",
            "\n    if [ -f \"ROOT/create-hangs\" ]; then : > \"ROOT/create-ready\"; sleep 30; fi ;;\n  *) exit 2",
        ),
    );
    fs::write(fixture.root.join("create-hangs"), "").unwrap();
    let engine = fixture.engine();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker = {
        let (engine, cancel) = (engine.clone(), cancel.clone());
        thread::spawn(move || engine.install_dependencies_cancellable("python", &cancel))
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while !fixture.root.join("create-ready").exists() {
        assert!(
            Instant::now() < deadline,
            "environment creation did not start"
        );
        thread::sleep(Duration::from_millis(10));
    }
    cancel.store(true, Ordering::Release);
    assert!(
        worker
            .join()
            .unwrap()
            .unwrap_err()
            .message
            .contains("cancelled")
    );
    let keep = fixture.root.join("env/venv/keep");
    fs::write(&keep, "existing packages").unwrap();
    fs::remove_file(fixture.root.join("create-hangs")).unwrap();
    let report = engine.install_dependencies("python").unwrap();
    assert_eq!(report["install"]["status"], "complete");
    assert_eq!(
        actions(&report["install"]),
        ["Repair Python package installer", "Check pip"]
    );
    assert_eq!(fs::read_to_string(keep).unwrap(), "existing packages");
    assert_eq!(fixture.log().matches("base -m venv").count(), 1);
    assert!(fixture.root.join("pip-ready").exists());
}

#[test]
fn failed_pip_repair_does_not_select_or_remove_the_environment() {
    let fixture = Fixture::new("repair-pip-fails");
    fs::create_dir_all(fixture.root.join("env/venv/bin")).unwrap();
    fs::write(
        fixture.root.join("env/environment.json"),
        r#"{"format_version":1}"#,
    )
    .unwrap();
    fixture.script(
        "env/venv/bin/python",
        &VENV_PYTHON.replace(
            "  -I) echo 3.12.11 ;;",
            "  -I) case \"$3\" in pip|ensurepip) echo 'pip bootstrap failed' >&2; exit 1 ;; *) echo 3.12.11 ;; esac ;;",
        ),
    );
    let engine = fixture.engine();
    let error = engine.install_dependencies("python").unwrap_err();
    assert!(error.message.contains("pip bootstrap failed"), "{error}");
    assert!(fixture.managed_python().is_file());
    assert!(!fixture.config().apply_selected_environment());
    assert_eq!(engine.check_setup().unwrap()["python"]["version"], "3.15.0");
}

#[test]
fn failed_package_install_reports_a_bounded_tail_and_keeps_the_old_selection() {
    let fixture = Fixture::new("pip-fails");
    fixture.script("bin/python3.12", BASE_PYTHON);
    fs::write(fixture.root.join("pip-fails"), "").unwrap();
    let engine = fixture.engine();
    let error = engine.install_dependencies("cohere").unwrap_err();
    assert_eq!(error.code, ErrorCode::JobFailed);
    assert!(
        error.message.contains("No matching distribution"),
        "{}",
        error.message
    );
    let details = error.details.unwrap();
    assert_eq!(details["status"], "failed");
    let step = details["steps"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(step["status"], "failed");
    assert_eq!(step["exit_code"], 1);
    assert!(step["output"].as_str().unwrap().len() <= 16 * 1_024 + 64);
    assert!(!fixture.config().apply_selected_environment());
}

#[test]
fn cancelling_a_running_install_stops_its_process_group_and_allows_a_retry() {
    let fixture = Fixture::new("cancel");
    fixture.script("bin/python3.12", BASE_PYTHON);
    fs::write(fixture.root.join("pip-hangs"), "").unwrap();
    let engine = fixture.engine();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker = {
        let (engine, cancel) = (engine.clone(), cancel.clone());
        thread::spawn(move || engine.install_dependencies_cancellable("downloads", &cancel))
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while !fixture.root.join("ready").exists() {
        assert!(Instant::now() < deadline, "pip did not start");
        thread::sleep(Duration::from_millis(10));
    }
    // A second install must wait for the first one.
    let busy = engine.install_dependencies("yamnet").unwrap_err();
    assert_eq!(busy.code, ErrorCode::Conflict);

    let started = Instant::now();
    cancel.store(true, Ordering::Release);
    let error = worker.join().unwrap().unwrap_err();
    assert!(error.message.contains("cancelled"), "{}", error.message);
    assert_eq!(error.details.unwrap()["status"], "cancelled");
    assert!(started.elapsed() < Duration::from_secs(4));
    for name in ["helper.pid", "child.pid"] {
        let pid = fs::read_to_string(fixture.root.join(name)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while alive(pid.trim()) {
            assert!(Instant::now() < deadline, "{name} is still running");
            thread::sleep(Duration::from_millis(20));
        }
    }

    fs::remove_file(fixture.root.join("pip-hangs")).unwrap();
    let report = engine.install_dependencies("downloads").unwrap();
    assert_eq!(report["install"]["status"], "complete");
}

#[test]
fn separate_engines_lock_the_shared_environment_before_running_any_program() {
    let fixture = Fixture::new("shared-environment");
    fixture.script("bin/python3.12", BASE_PYTHON);
    fs::write(fixture.root.join("pip-hangs"), "").unwrap();
    let engine = fixture.engine();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker = {
        let (engine, cancel) = (engine.clone(), cancel.clone());
        thread::spawn(move || engine.install_dependencies_cancellable("downloads", &cancel))
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while !fixture.root.join("ready").exists() {
        assert!(Instant::now() < deadline, "first install did not start");
        thread::sleep(Duration::from_millis(10));
    }
    let before = fixture.log();
    let error = fixture.engine().install_dependencies("python").unwrap_err();
    assert_eq!(error.code, ErrorCode::Conflict);
    assert!(error.message.contains("Another CliptIt process"));
    assert_eq!(fixture.log(), before);
    cancel.store(true, Ordering::Release);
    assert!(
        worker
            .join()
            .unwrap()
            .unwrap_err()
            .message
            .contains("cancelled")
    );
    fs::remove_file(fixture.root.join("pip-hangs")).unwrap();
    assert_eq!(
        fixture.engine().install_dependencies("python").unwrap()["install"]["status"],
        "complete"
    );
}

#[test]
fn shutdown_refuses_new_installs_before_any_program_starts() {
    let fixture = Fixture::new("shutdown");
    fixture.script("bin/python3.12", BASE_PYTHON);
    let engine = fixture.engine();
    assert!(engine.shutdown_jobs());
    let error = engine.install_dependencies("python").unwrap_err();
    assert!(error.message.contains("cancelled"));
    assert!(fixture.log().is_empty());
    assert!(!fixture.root.join("env").exists());
}

#[test]
fn missing_python_312_gives_an_actionable_error_or_uses_uv_without_downloads() {
    let fixture = Fixture::new("no-python");
    let engine = fixture.engine();
    let error = engine.install_dependencies("python").unwrap_err();
    assert_eq!(error.code, ErrorCode::NotFound);
    assert!(error.message.contains("python.org"), "{}", error.message);

    // A package manager turns the advice toward the tools group.
    fixture.script("bin/brew", BREW);
    let error = engine.install_dependencies("python").unwrap_err();
    assert!(error.message.contains("\"tools\""), "{}", error.message);

    // uv can create the environment from a Python build it already has.
    fixture.script("bin/uv", UV);
    let report = engine.install_dependencies("python").unwrap();
    assert!(fixture.log().contains(&format!(
        "uv venv --seed --allow-existing --no-python-downloads --python 3.12 {}",
        fixture.root.join("env/venv").display()
    )));
    assert_eq!(report["python"]["version"], "3.12.11");
}

#[test]
fn tools_group_uses_homebrew_and_reports_remaining_manual_steps() {
    let fixture = Fixture::new("tools");
    let engine = fixture.engine();
    let report = engine.install_dependencies("tools").unwrap();
    assert_eq!(report["install"]["status"], "incomplete");
    assert!(actions(&report["install"]).is_empty());
    assert_eq!(
        report["install"]["manual_steps"].as_array().unwrap().len(),
        2
    );

    fixture.script("bin/brew", BREW);
    let report = engine.install_dependencies("tools").unwrap();
    let log = fixture.log();
    assert!(log.contains("brew install ffmpeg"), "{log}");
    assert!(log.contains("brew install python@3.12"), "{log}");
    // Helpers use the installer's search path, including a package manager's
    // directory that the GUI launcher did not put on the process PATH.
    assert_eq!(report["install"]["status"], "complete");
    // The tools group never changes the selected interpreter.
    assert_eq!(report["python"]["version"], "3.15.0");
}

#[test]
fn installer_uses_a_selected_python_outside_the_search_directories() {
    let fixture = Fixture::new("selected-python");
    fixture.script("custom-python", BASE_PYTHON);
    let mut config = fixture.config();
    config.python_program = fixture.root.join("custom-python");
    let engine = Engine::new(Project::default()).with_helper_config(config);
    let report = engine.install_dependencies("python").unwrap();
    assert_eq!(report["python"]["version"], "3.12.11");
    assert!(fixture.log().contains("base -m venv"));
}

#[test]
fn setup_helpers_find_tools_outside_the_gui_launchers_path() {
    let fixture = Fixture::new("tool-path");
    fixture.script("bin/ffmpeg", "#!/bin/sh\nexit 0\n");
    fixture.script(
        "bin/python3",
        &OLD_PYTHON.replace(
            "case \"$1\" in",
            "command -v ffmpeg > \"ROOT/ffmpeg-path\"\ncase \"$1\" in",
        ),
    );
    fixture.engine().check_setup().unwrap();
    let found = fs::read_to_string(fixture.root.join("ffmpeg-path")).unwrap();
    assert_eq!(
        found.trim(),
        fixture.root.join("bin/ffmpeg").to_str().unwrap()
    );
}

#[test]
fn installer_never_replaces_a_directory_it_did_not_create() {
    let fixture = Fixture::new("foreign");
    fixture.script("bin/python3.12", BASE_PYTHON);
    fs::create_dir_all(fixture.root.join("env/venv")).unwrap();
    fs::write(fixture.root.join("env/venv/keep"), "user data").unwrap();
    let error = fixture.engine().install_dependencies("python").unwrap_err();
    assert_eq!(error.code, ErrorCode::Conflict);
    assert!(Path::new(&fixture.root.join("env/venv/keep")).exists());
}

#[test]
fn a_failed_attempt_does_not_claim_a_later_user_created_environment() {
    let fixture = Fixture::new("later-foreign-env");
    let engine = fixture.engine();
    assert!(engine.install_dependencies("python").is_err());
    fs::create_dir_all(fixture.root.join("env/venv")).unwrap();
    let keep = fixture.root.join("env/venv/user-file");
    fs::write(&keep, "user data").unwrap();
    fixture.script("bin/python3.12", BASE_PYTHON);
    let error = engine.install_dependencies("python").unwrap_err();
    assert_eq!(error.code, ErrorCode::Conflict);
    assert_eq!(fs::read_to_string(keep).unwrap(), "user data");
}

#[test]
fn a_probe_timeout_preserves_the_owned_environment() {
    let fixture = Fixture::new("probe-timeout");
    fs::create_dir_all(fixture.root.join("env/venv/bin")).unwrap();
    fs::write(
        fixture.root.join("env/environment.json"),
        r#"{"format_version":1}"#,
    )
    .unwrap();
    fs::write(
        fixture.root.join("env/venv/.cliptit-created.json"),
        r#"{"format_version":1}"#,
    )
    .unwrap();
    fixture.script("env/venv/bin/python", "#!/bin/sh\nsleep 30\n");
    let keep = fixture.root.join("env/venv/user-file");
    fs::write(&keep, "installed packages").unwrap();
    fixture.script("bin/python3.12", BASE_PYTHON);
    let error = fixture.engine().install_dependencies("python").unwrap_err();
    assert!(
        error.message.contains("timed out") || error.message.contains("time limit"),
        "{error}"
    );
    assert_eq!(fs::read_to_string(keep).unwrap(), "installed packages");
    assert!(!fixture.log().contains("base -m venv"));
}

#[test]
fn tools_report_incomplete_if_a_successful_manager_does_not_provide_python() {
    let fixture = Fixture::new("manager-no-python");
    fixture.script("bin/brew", BREW);
    fs::write(fixture.root.join("skip-python"), "").unwrap();
    let report = fixture.engine().install_dependencies("tools").unwrap();
    assert_eq!(report["install"]["status"], "incomplete");
    assert!(
        report["install"]["manual_steps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|step| step
                .as_str()
                .unwrap()
                .contains("Python 3.12 is still unavailable"))
    );
}

#[test]
fn a_failed_final_probe_keeps_the_previous_selection() {
    let fixture = Fixture::new("final-probe");
    fixture.script("bin/python3.12", BASE_PYTHON);
    fixture.script(
        "venv-python",
        &VENV_PYTHON
            .replace(
                "  -I) echo 3.12.11 ;;",
                "  -I) if [ -f \"ROOT/final-broken\" ]; then exit 1; fi; echo 3.12.11 ;;",
            )
            .replace(
                "echo \"Successfully installed fake\"",
                ": > \"ROOT/final-broken\"; echo \"Successfully installed fake\"",
            ),
    );
    let engine = fixture.engine();
    let error = engine.install_dependencies("downloads").unwrap_err();
    assert!(
        error.message.contains("previous selection was kept"),
        "{error}"
    );
    assert!(!fixture.config().apply_selected_environment());
    assert_eq!(engine.check_setup().unwrap()["python"]["version"], "3.15.0");
}

#[test]
fn cancellation_of_the_final_setup_check_keeps_the_completed_install() {
    let fixture = Fixture::new("cancel-final-check");
    fixture.script("bin/python3.12", BASE_PYTHON);
    fixture.script(
        "venv-python",
        &VENV_PYTHON.replace(
            "  *) echo 'REPORT_312' ;;",
            "  *) : > \"ROOT/doctor-ready\"; sleep 30 ;;",
        ),
    );
    let engine = fixture.engine();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker = {
        let (engine, cancel) = (engine.clone(), cancel.clone());
        thread::spawn(move || engine.install_dependencies_cancellable("python", &cancel))
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while !fixture.root.join("doctor-ready").exists() {
        assert!(Instant::now() < deadline, "final doctor did not start");
        thread::sleep(Duration::from_millis(10));
    }
    cancel.store(true, Ordering::Release);
    let report = worker.join().unwrap().unwrap();
    assert_eq!(report["install"]["status"], "complete");
    assert_eq!(report["setup_check"]["status"], "cancelled");
    assert!(fixture.config().apply_selected_environment());
}

#[test]
fn command_layer_documents_and_validates_the_install_command() {
    let discovery = Engine::command_discovery();
    let entry = discovery["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["command"] == "install_dependencies")
        .unwrap();
    assert_eq!(entry["example"]["feature"], "downloads");
    let engine = Engine::new(Project::default());
    let error = engine
        .execute_json(json!({"command":"install_dependencies","feature":"everything"}))
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidCommand);
    assert_eq!(
        engine.install_dependencies("everything").unwrap_err().code,
        ErrorCode::Validation
    );
}

fn alive(pid: &str) -> bool {
    let output = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", pid])
        .output()
        .expect("cannot inspect the cancelled process");
    let stat = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        assert!(
            output.status.code() == Some(1) && stat.trim().is_empty() && output.stderr.is_empty(),
            "ps failed to inspect {pid}: {output:?}"
        );
        return false;
    }
    assert!(
        !stat.trim().is_empty(),
        "ps returned no process status for {pid}"
    );
    !stat.trim().starts_with('Z')
}
