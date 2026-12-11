//! Explicit dependency installation into a managed local Python environment.
//!
//! Nothing here runs at startup. Each install is one explicit user action for
//! one package group. Programs run from argument arrays, never through a
//! shell. The installer never touches model weights or recordings.

use crate::{
    CoreError, Engine, ErrorCode, HelperConfig,
    jobs::terminate_helper,
    persistence::{atomic_json, atomic_json_bounded, read_json},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

const STATE_FILE: &str = "environment.json";
const VENV_MARKER: &str = ".cliptit-created.json";
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const CREATE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const INSTALL_TIMEOUT: Duration = Duration::from_secs(60 * 60);
/// Each step keeps only the end of its output. Errors usually appear last.
const MAX_STEP_OUTPUT: usize = 16 * 1_024;
const MAX_STDOUT_HEAD: usize = 4 * 1_024;
const VERSION_SCRIPT: &str = "import sys; print('%d.%d.%d' % sys.version_info[:3])";

/// An installable dependency group. Large ML groups install only on request.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DependencyFeature {
    /// FFmpeg, ffprobe, and Python 3.12 through an installed package manager.
    Tools,
    /// The managed Python 3.12 environment without optional packages.
    Python,
    Downloads,
    Yamnet,
    Parakeet,
    Cohere,
}

impl DependencyFeature {
    pub const ALL: [Self; 6] = [
        Self::Tools,
        Self::Python,
        Self::Downloads,
        Self::Yamnet,
        Self::Parakeet,
        Self::Cohere,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tools => "tools",
            Self::Python => "python",
            Self::Downloads => "downloads",
            Self::Yamnet => "yamnet",
            Self::Parakeet => "parakeet",
            Self::Cohere => "cohere",
        }
    }

    pub fn parse(value: &str) -> Result<Self, CoreError> {
        Self::ALL
            .into_iter()
            .find(|feature| feature.as_str() == value)
            .ok_or_else(|| {
                CoreError::validation(format!(
                    "Unknown dependency group {value:?}. Use one of: tools, python, downloads, yamnet, parakeet, cohere."
                ))
            })
    }

    /// The `helpers/pyproject.toml` extra for this group.
    fn extra(self) -> Option<&'static str> {
        match self {
            Self::Tools | Self::Python => None,
            Self::Downloads => Some("downloads"),
            Self::Yamnet => Some("yamnet"),
            Self::Parakeet => Some("parakeet"),
            Self::Cohere => Some("cohere"),
        }
    }
}

/// Saved beside the managed environment. Its presence also marks the
/// directory as created by CliptIt, so only then may the installer replace it.
#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct EnvironmentState {
    format_version: u32,
    selected: bool,
    python_version: Option<String>,
    features: Vec<String>,
}

fn load_state(root: &Path) -> Option<EnvironmentState> {
    read_json(&root.join(STATE_FILE), 64 * 1_024)
        .ok()
        .and_then(|value| serde_json::from_value(value).ok())
}

fn venv_dir(config: &HelperConfig) -> PathBuf {
    config.managed_env_dir.join("venv")
}

fn venv_python(venv: &Path) -> PathBuf {
    if cfg!(windows) {
        venv.join("Scripts/python.exe")
    } else {
        venv.join("bin/python")
    }
}

impl HelperConfig {
    /// Give helpers the same tool search path as the installer. GUI launchers
    /// can omit package manager directories from the inherited PATH.
    pub(crate) fn configure_search_path(&self, command: &mut Command) -> Result<(), CoreError> {
        let mut dirs = self.search_dirs.clone();
        if let Some(path) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path) {
                if !dirs.contains(&dir) {
                    dirs.push(dir);
                }
            }
        }
        dirs.retain(|dir| std::env::join_paths([dir]).is_ok());
        let path = std::env::join_paths(dirs)
            .map_err(|error| CoreError::validation(format!("Invalid tool search path: {error}")))?;
        command.env("PATH", path);
        Ok(())
    }

    /// The interpreter of the managed environment, whether or not it exists.
    pub fn managed_python(&self) -> PathBuf {
        venv_python(&venv_dir(self))
    }

    /// Select the managed environment if an earlier install selected it.
    /// Hosts call this at startup unless the user set an explicit Python.
    pub fn apply_selected_environment(&mut self) -> bool {
        let python = self.managed_python();
        match load_state(&self.managed_env_dir) {
            Some(state) if state.selected && python.is_file() => {
                self.python_program = python;
                true
            }
            _ => false,
        }
    }
}

/// PATH plus the usual package manager locations. A GUI launch on macOS
/// often has a short PATH that omits Homebrew and uv.
pub(crate) fn default_search_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    let home =
        std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    if let Some(home) = &home {
        dirs.push(home.join(".local/bin"));
        dirs.push(home.join(".cargo/bin"));
    }
    if cfg!(windows) {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            dirs.push(PathBuf::from(local).join("Microsoft/WindowsApps"));
        }
    } else {
        for dir in [
            "/opt/homebrew/bin",
            "/usr/local/bin",
            "/home/linuxbrew/.linuxbrew/bin",
            "/Library/Frameworks/Python.framework/Versions/3.12/bin",
        ] {
            dirs.push(dir.into());
        }
    }
    let mut unique = Vec::new();
    for dir in dirs {
        if !dir.as_os_str().is_empty()
            && std::env::join_paths([&dir]).is_ok()
            && !unique.contains(&dir)
        {
            unique.push(dir);
        }
    }
    unique
}

pub(crate) fn find_program(name: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    let file = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    dirs.iter()
        .map(|dir| dir.join(&file))
        .find(|path| is_executable(path))
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

// Follow launcher links until the interpreter is next to its standard library.
// Keep a manager's version-family directory link so patch upgrades can retarget it.
fn environment_interpreter(path: PathBuf) -> PathBuf {
    #[cfg(unix)]
    {
        let mut current = path;
        for _ in 0..40 {
            if current
                .parent()
                .and_then(Path::parent)
                .is_some_and(|root| root.join("lib/python3.12/encodings").is_dir())
            {
                return current;
            }
            let Ok(target) = fs::read_link(&current) else {
                break;
            };
            current = if target.is_absolute() {
                target
            } else {
                current.parent().unwrap_or(Path::new(".")).join(target)
            };
        }
        fs::canonicalize(&current).unwrap_or(current)
    }
    #[cfg(not(unix))]
    {
        path
    }
}

fn is_supported_python(version: &str) -> bool {
    version == "3.12" || version.starts_with("3.12.")
}

fn cancelled() -> CoreError {
    let mut error = CoreError::new(ErrorCode::Io, "The dependency installation was cancelled");
    error.details = Some(json!({"status": "cancelled"}));
    error
}

/// Cheap installer facts for the setup report. This runs no subprocess.
pub(crate) fn installer_status(config: &HelperConfig, report: &Value) -> Value {
    let dirs = &config.search_dirs;
    let python = config.managed_python();
    let version = report["python"]["version"].as_str().unwrap_or_default();
    let supported = is_supported_python(version);
    let python312 = find_program("python3.12", dirs)
        .or_else(|| cfg!(windows).then(|| find_program("py", dirs)).flatten());
    let uv = find_program("uv", dirs);
    let brew = find_program("brew", dirs);
    let winget = cfg!(windows)
        .then(|| find_program("winget", dirs))
        .flatten();
    let manager = uv.is_some() || brew.is_some() || winget.is_some();
    let ffmpeg_missing =
        report["programs"]["ffmpeg"].is_null() || report["programs"]["ffprobe"].is_null();
    let recommendation = if !supported {
        let first = if python312.is_some() || uv.is_some() {
            ""
        } else if manager {
            "Install the \"tools\" group first, then "
        } else {
            "Install Python 3.12 from python.org first, then "
        };
        Some(format!(
            "Python {version} is not the tested version. {first}install the \"python\" group (or a package group) to create and select a managed Python 3.12 environment."
        ))
    } else if ffmpeg_missing {
        Some(if brew.is_some() || winget.is_some() {
            "Install the \"tools\" group to add FFmpeg and ffprobe.".to_string()
        } else {
            "Install FFmpeg and ffprobe with your system package manager, then check setup again."
                .to_string()
        })
    } else {
        None
    };
    json!({
        "groups": DependencyFeature::ALL.map(DependencyFeature::as_str),
        "selected_python": config.python_program.to_string_lossy(),
        "python_supported": supported,
        "environment": {
            "path": venv_dir(config).to_string_lossy(),
            "python": python.to_string_lossy(),
            "exists": python.is_file(),
            "active": config.python_program == python,
        },
        "python312": python312.as_ref().map(|path| path.to_string_lossy()),
        "package_managers": {
            "uv": uv.as_ref().map(|path| path.to_string_lossy()),
            "brew": brew.as_ref().map(|path| path.to_string_lossy()),
            "winget": winget.as_ref().map(|path| path.to_string_lossy()),
        },
        "recommendation": recommendation,
    })
}

// Release the lock explicitly before closing our handle. A concurrently
// spawned child can briefly inherit a duplicate before its exec closes it.
struct EnvironmentLock(fs::File);

impl Drop for EnvironmentLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

struct InstallGuard<'a>(&'a Engine);
impl Drop for InstallGuard<'_> {
    fn drop(&mut self) {
        self.0.lock().install_active = false;
    }
}

struct ProcessOutput {
    success: bool,
    exit_code: Option<i32>,
    stdout_head: String,
    tail: String,
}

#[derive(Default)]
struct Capture {
    tail: Vec<u8>,
    stdout_head: Vec<u8>,
    truncated: bool,
}

fn capture(reader: impl Read, capture: Arc<Mutex<Capture>>, stdout: bool) {
    let mut reader = reader;
    let mut buffer = [0_u8; 8 * 1_024];
    loop {
        let count = match reader.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(count) => count,
        };
        let mut capture = capture.lock().unwrap_or_else(|error| error.into_inner());
        if stdout && capture.stdout_head.len() < MAX_STDOUT_HEAD {
            let room = MAX_STDOUT_HEAD - capture.stdout_head.len();
            capture
                .stdout_head
                .extend_from_slice(&buffer[..count.min(room)]);
        }
        capture.tail.extend_from_slice(&buffer[..count]);
        if capture.tail.len() > MAX_STEP_OUTPUT {
            let excess = capture.tail.len() - MAX_STEP_OUTPUT;
            capture.tail.drain(..excess);
            capture.truncated = true;
        }
    }
}

struct Installer<'a> {
    engine: &'a Engine,
    cancel: &'a AtomicBool,
    config: HelperConfig,
    steps: Vec<Value>,
    notes: Vec<String>,
    manual_steps: Vec<String>,
}

impl Installer<'_> {
    fn stopped(&self) -> bool {
        self.cancel.load(Ordering::Acquire) || self.engine.lock().jobs_shutdown
    }

    fn find(&self, name: &str) -> Option<PathBuf> {
        find_program(name, &self.config.search_dirs)
    }

    fn summary(&self, feature: DependencyFeature, status: &str) -> Value {
        json!({
            "feature": feature.as_str(),
            "status": status,
            "environment": venv_dir(&self.config).to_string_lossy(),
            "selected_python": self.engine.lock().helper_config.python_program.to_string_lossy(),
            "steps": self.steps,
            "notes": self.notes,
            "manual_steps": self.manual_steps,
        })
    }

    /// Run one program with a bounded output tail. Cancellation and shutdown
    /// stop the whole process group, including build subprocesses.
    fn run(
        &mut self,
        action: &str,
        program: &Path,
        args: &[OsString],
        timeout: Duration,
        record: bool,
    ) -> Result<ProcessOutput, CoreError> {
        if self.stopped() {
            return Err(cancelled());
        }
        let started = Instant::now();
        let mut command = Command::new(program);
        self.config.configure_search_path(&mut command)?;
        command
            .args(args)
            .env("PIP_NO_INPUT", "1")
            .env("PIP_DISABLE_PIP_VERSION_CHECK", "1")
            .env("HOMEBREW_NO_ENV_HINTS", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = command.spawn().map_err(|error| {
            CoreError::new(
                ErrorCode::Io,
                format!("Cannot start {}: {error}", program.display()),
            )
        })?;
        let output = Arc::new(Mutex::new(Capture::default()));
        let (done_tx, done_rx) = mpsc::channel();
        for (stream, is_stdout) in [
            (
                child
                    .stdout
                    .take()
                    .map(|s| Box::new(s) as Box<dyn Read + Send>),
                true,
            ),
            (
                child
                    .stderr
                    .take()
                    .map(|s| Box::new(s) as Box<dyn Read + Send>),
                false,
            ),
        ] {
            let (output, done_tx) = (output.clone(), done_tx.clone());
            thread::spawn(move || {
                if let Some(stream) = stream {
                    capture(stream, output, is_stdout);
                }
                let _ = done_tx.send(());
            });
        }
        let deadline = started + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) if self.stopped() => {
                    // SIGTERM first: pip and Homebrew can then clean up.
                    terminate_helper(&mut child);
                    let _ = child.wait();
                    break Err(cancelled());
                }
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
                result => {
                    terminate_helper(&mut child);
                    let _ = child.wait();
                    break Err(match result {
                        Err(error) => CoreError::from(error),
                        _ => CoreError::new(
                            ErrorCode::Io,
                            format!("{action} timed out after {} s", timeout.as_secs()),
                        ),
                    });
                }
            }
        };
        #[cfg(unix)]
        // SAFETY: this group belongs to this step only. Descendants can still
        // hold the output pipes after the direct child exits.
        unsafe {
            libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
        }
        let read_deadline = Instant::now() + Duration::from_secs(2);
        for _ in 0..2 {
            let _ = done_rx.recv_timeout(read_deadline.saturating_duration_since(Instant::now()));
        }
        let (tail, stdout_head) = {
            let capture = output.lock().unwrap_or_else(|error| error.into_inner());
            let mut tail = String::from_utf8_lossy(&capture.tail).into_owned();
            if capture.truncated {
                tail.insert_str(0, "[earlier output omitted]\n");
            }
            (
                tail,
                String::from_utf8_lossy(&capture.stdout_head).into_owned(),
            )
        };
        let outcome = match &status {
            Ok(status) if status.success() => "succeeded",
            Ok(_) => "failed",
            Err(error) if error.message.contains("cancelled") => "cancelled",
            Err(_) => "stopped",
        };
        if record {
            self.steps.push(json!({
                "action": action,
                "program": program.to_string_lossy(),
                "args": args.iter().map(|arg| arg.to_string_lossy()).collect::<Vec<_>>(),
                "status": outcome,
                "exit_code": status.as_ref().ok().and_then(|status| status.code()),
                "duration_ms": started.elapsed().as_millis() as u64,
                "output": tail,
            }));
        }
        let status = status?;
        Ok(ProcessOutput {
            success: status.success(),
            exit_code: status.code(),
            stdout_head,
            tail,
        })
    }

    fn run_required(
        &mut self,
        feature: DependencyFeature,
        action: &str,
        program: &Path,
        args: Vec<OsString>,
        timeout: Duration,
    ) -> Result<(), CoreError> {
        let output = self
            .run(action, program, &args, timeout, true)
            .map_err(|error| self.with_details(error, feature, "failed"))?;
        if output.success {
            return Ok(());
        }
        let last_line = output
            .tail
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("")
            .trim()
            .to_string();
        let code = output
            .exit_code
            .map_or("a signal".to_string(), |code| format!("exit code {code}"));
        let error = CoreError::new(
            ErrorCode::JobFailed,
            format!("{action} failed with {code}: {last_line}"),
        );
        Err(self.with_details(error, feature, "failed"))
    }

    fn with_details(
        &self,
        mut error: CoreError,
        feature: DependencyFeature,
        status: &str,
    ) -> CoreError {
        let status = if error
            .details
            .as_ref()
            .is_some_and(|details| details["status"] == "cancelled")
        {
            "cancelled"
        } else {
            status
        };
        error.details = Some(self.summary(feature, status));
        error
    }

    /// Return the Python version, or `None` if the program is not usable.
    fn probe(&mut self, program: &Path, prefix: &[&str]) -> Result<Option<String>, CoreError> {
        let mut args: Vec<OsString> = prefix.iter().map(OsString::from).collect();
        args.extend(["-I", "-c", VERSION_SCRIPT].map(OsString::from));
        match self.run("probe", program, &args, PROBE_TIMEOUT, false) {
            Ok(output) if output.success => Ok(output
                .stdout_head
                .lines()
                .next()
                .map(|line| line.trim().to_string())
                .filter(|line| !line.is_empty())),
            Ok(_) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Find an installed Python 3.12 interpreter and its argument prefix.
    fn base_python(&mut self) -> Result<Option<(PathBuf, Vec<&'static str>)>, CoreError> {
        let configured = self.config.python_program.clone();
        let configured = if configured.components().count() == 1 {
            self.find(configured.to_str().unwrap_or_default())
                .unwrap_or(configured)
        } else {
            configured
        };
        let mut candidates: Vec<(PathBuf, Vec<&'static str>)> = vec![(configured, vec![])];
        for (name, prefix) in [
            ("python3.12", vec![]),
            ("py", vec!["-3.12"]),
            ("python3", vec![]),
            ("python", vec![]),
        ] {
            if name == "py" && !cfg!(windows) {
                continue;
            }
            if let Some(path) = self.find(name)
                && !candidates.iter().any(|(known, _)| known == &path)
            {
                candidates.push((path, prefix));
            }
        }
        for (path, prefix) in candidates {
            // A bare unresolved command must retain normal PATH lookup.
            let path = if path.components().count() > 1 {
                environment_interpreter(path)
            } else {
                path
            };
            match self.probe(&path, &prefix) {
                Ok(Some(version)) if is_supported_python(&version) => {
                    return Ok(Some((path, prefix)));
                }
                Err(error) if self.stopped() => return Err(error),
                _ => {}
            }
        }
        if let Some(uv) = self.find("uv") {
            let args = [
                "python",
                "find",
                "--system",
                "--no-python-downloads",
                "3.12",
            ]
            .map(OsString::from);
            match self.run("Find Python 3.12", &uv, &args, PROBE_TIMEOUT, false) {
                Ok(output) if output.success => {
                    if let Some(path) = output
                        .stdout_head
                        .lines()
                        .next()
                        .filter(|line| !line.trim().is_empty())
                    {
                        let path = environment_interpreter(PathBuf::from(path.trim()));
                        match self.probe(&path, &[]) {
                            Ok(Some(version)) if is_supported_python(&version) => {
                                return Ok(Some((path, vec![])));
                            }
                            Err(error) if self.stopped() => return Err(error),
                            _ => {}
                        }
                    }
                }
                Err(error) if self.stopped() => return Err(error),
                _ => {}
            }
        }
        Ok(None)
    }

    fn python_missing(&self, feature: DependencyFeature) -> CoreError {
        let manager = ["uv", "brew", "winget"]
            .into_iter()
            .any(|name| self.find(name).is_some());
        let message = if manager {
            "Python 3.12 was not found. Install the \"tools\" group to add it with your package manager, then retry."
        } else {
            "Python 3.12 was not found, and no supported package manager (uv, Homebrew, or winget) is installed. Install Python 3.12 from https://www.python.org/downloads/, then retry."
        };
        let error = CoreError::new(ErrorCode::NotFound, message);
        self.with_details(error, feature, "failed")
    }

    /// Reuse or create the managed Python 3.12 environment.
    fn ensure_environment(&mut self, feature: DependencyFeature) -> Result<PathBuf, CoreError> {
        let root = self.config.managed_env_dir.clone();
        let venv = venv_dir(&self.config);
        let python = venv_python(&venv);
        let owned = root.join(STATE_FILE).is_file();
        if venv.exists() {
            if !owned {
                let error = CoreError::new(
                    ErrorCode::Conflict,
                    format!(
                        "{} exists, but CliptIt did not create it. Move it away, or set CLIPTIT_PYTHON_ENV to another directory.",
                        venv.display()
                    ),
                );
                return Err(self.with_details(error, feature, "failed"));
            }
            if python.is_file()
                && self
                    .probe(&python, &[])?
                    .is_some_and(|version| is_supported_python(&version))
            {
                self.ensure_pip(feature, &python)?;
                self.notes
                    .push("Reused the managed Python 3.12 environment.".into());
                return Ok(python);
            }
            let created_here = read_json(&venv.join(VENV_MARKER), 1024)
                .is_ok_and(|marker| marker["format_version"] == 1);
            if !created_here {
                return Err(self.with_details(CoreError::new(ErrorCode::Conflict,
                    "The existing environment is not usable, and its directory was not created by CliptIt. It was left unchanged. Move it aside or select another CLIPTIT_PYTHON_ENV directory."), feature, "failed"));
            }
            self.notes.push(
                "Recreated the managed environment because it was incomplete or used another Python version.".into(),
            );
            fs::remove_dir_all(&venv)?;
        }
        fs::create_dir_all(&root)?;
        if !owned {
            // Claim the directory first, so a failed creation can be retried.
            atomic_json(
                &root.join(STATE_FILE),
                &EnvironmentState {
                    format_version: 1,
                    ..EnvironmentState::default()
                },
            )?;
        }
        let base = self.base_python()?;
        let uv = if base.is_none() {
            self.find("uv")
        } else {
            None
        };
        if base.is_none() && uv.is_none() {
            return Err(self.python_missing(feature));
        }
        fs::create_dir(&venv)?;
        atomic_json(&venv.join(VENV_MARKER), &json!({"format_version":1}))?;
        let venv_arg = venv.clone().into_os_string();
        if let Some((base, prefix)) = base {
            let mut args: Vec<OsString> = prefix.iter().map(OsString::from).collect();
            args.extend([OsString::from("-m"), "venv".into(), venv_arg]);
            self.run_required(
                feature,
                "Create Python environment",
                &base,
                args,
                CREATE_TIMEOUT,
            )?;
        } else if let Some(uv) = uv {
            // uv also finds Python builds it installed. It must not fetch one here.
            let args = [
                "venv",
                "--seed",
                "--allow-existing",
                "--no-python-downloads",
                "--python",
                "3.12",
            ]
            .map(OsString::from)
            .into_iter()
            .chain([venv_arg])
            .collect();
            self.run_required(
                feature,
                "Create Python environment",
                &uv,
                args,
                CREATE_TIMEOUT,
            )?;
        } else {
            return Err(self.python_missing(feature));
        }
        match self.probe(&python, &[])? {
            Some(version) if is_supported_python(&version) => {
                self.ensure_pip(feature, &python)?;
                Ok(python)
            }
            version => {
                let error = CoreError::new(
                    ErrorCode::JobFailed,
                    format!(
                        "The new environment does not run Python 3.12 (found {}).",
                        version.as_deref().unwrap_or("no usable interpreter")
                    ),
                );
                Err(self.with_details(error, feature, "failed"))
            }
        }
    }

    fn ensure_pip(&mut self, feature: DependencyFeature, python: &Path) -> Result<(), CoreError> {
        let probe = ["-I", "-m", "pip", "--version"].map(OsString::from);
        let output = self
            .run("Check pip", python, &probe, PROBE_TIMEOUT, false)
            .map_err(|error| self.with_details(error, feature, "failed"))?;
        if output.success {
            return Ok(());
        }
        self.run_required(
            feature,
            "Repair Python package installer",
            python,
            ["-I", "-m", "ensurepip", "--upgrade", "--default-pip"]
                .map(OsString::from)
                .to_vec(),
            CREATE_TIMEOUT,
        )?;
        self.run_required(feature, "Check pip", python, probe.to_vec(), PROBE_TIMEOUT)
    }

    fn install_extra(
        &mut self,
        feature: DependencyFeature,
        python: &Path,
        extra: &str,
    ) -> Result<(), CoreError> {
        let helpers = self
            .config
            .script_path
            .parent()
            .and_then(|dir| fs::canonicalize(dir).ok())
            .filter(|dir| dir.join("pyproject.toml").is_file())
            .ok_or_else(|| {
                let error = CoreError::new(
                    ErrorCode::NotFound,
                    format!(
                        "The helper package (pyproject.toml) was not found beside {}.",
                        self.config.script_path.display()
                    ),
                );
                self.with_details(error, feature, "failed")
            })?;
        let helpers = helpers
            .to_str()
            .filter(|path| !path.contains(['[', ']']))
            .ok_or_else(|| {
                CoreError::validation("The helper package path must be UTF-8 without brackets")
            })?;
        let args = [
            "-m",
            "pip",
            "install",
            "--disable-pip-version-check",
            "--no-input",
        ]
        .map(OsString::from)
        .into_iter()
        .chain([OsString::from(format!("{helpers}[{extra}]"))])
        .collect();
        self.run_required(
            feature,
            &format!("Install {extra} packages"),
            python,
            args,
            INSTALL_TIMEOUT,
        )
    }

    fn install_tools(&mut self, feature: DependencyFeature) -> Result<(), CoreError> {
        let brew = self.find("brew");
        let winget = cfg!(windows).then(|| self.find("winget")).flatten();
        let uv = self.find("uv");
        let ffmpeg = self.find("ffmpeg");
        if ffmpeg.is_none() || self.find("ffprobe").is_none() {
            if let Some(brew) = &brew {
                let args = ["install", "ffmpeg"].map(OsString::from).to_vec();
                self.run_required(feature, "Install FFmpeg", brew, args, INSTALL_TIMEOUT)?;
            } else if let Some(winget) = &winget {
                let args = winget_args("Gyan.FFmpeg");
                self.run_required(feature, "Install FFmpeg", winget, args, INSTALL_TIMEOUT)?;
            } else {
                self.manual_steps.push(
                    "Install FFmpeg and ffprobe with your system package manager (for example, sudo apt install ffmpeg), then check setup again.".into(),
                );
            }
        } else {
            self.notes
                .push("FFmpeg and ffprobe are already installed.".into());
        }
        if (brew.is_some() || winget.is_some())
            && (self.find("ffmpeg").is_none() || self.find("ffprobe").is_none())
        {
            self.manual_steps.push(
                "FFmpeg or ffprobe is still unavailable. Check the package manager installation, then check setup again.".into(),
            );
        }
        if self.base_python()?.is_some() {
            self.notes.push("Python 3.12 is already installed.".into());
        } else if let Some(uv) = &uv {
            let args = ["python", "install", "3.12"].map(OsString::from).to_vec();
            self.run_required(feature, "Install Python 3.12", uv, args, INSTALL_TIMEOUT)?;
        } else if let Some(brew) = &brew {
            let args = ["install", "python@3.12"].map(OsString::from).to_vec();
            self.run_required(feature, "Install Python 3.12", brew, args, INSTALL_TIMEOUT)?;
        } else if let Some(winget) = &winget {
            let args = winget_args("Python.Python.3.12");
            self.run_required(
                feature,
                "Install Python 3.12",
                winget,
                args,
                INSTALL_TIMEOUT,
            )?;
        } else {
            self.manual_steps.push(
                "Install Python 3.12 from https://www.python.org/downloads/ or your package manager, then install the \"python\" group.".into(),
            );
        }
        if self.base_python()?.is_none()
            && !self
                .manual_steps
                .iter()
                .any(|step| step.contains("Python 3.12"))
        {
            self.manual_steps.push("Python 3.12 is still unavailable. Check the package manager installation, then install the Python group.".into());
        }
        Ok(())
    }

    fn select(&mut self, python: PathBuf, feature: DependencyFeature) -> Result<(), CoreError> {
        let root = self.config.managed_env_dir.clone();
        let mut state = load_state(&root).unwrap_or_default();
        state.format_version = 1;
        let version = self
            .probe(&python, &[])?
            .filter(|version| is_supported_python(version))
            .ok_or_else(|| {
                CoreError::new(
                    ErrorCode::JobFailed,
                    "Python 3.12 could not be verified. The previous selection was kept.",
                )
            })?;
        state.selected = true;
        state.python_version = Some(version);
        if let Some(extra) = feature.extra()
            && !state.features.iter().any(|known| known == extra)
        {
            state.features.push(extra.into());
        }
        let write = atomic_json_bounded(&root.join(STATE_FILE), &state, 64 * 1024);
        if write.as_ref().map_or_else(|error| error.replaced, |_| true) {
            self.engine.lock().helper_config.python_program = python.clone();
        }
        write.map_err(|error| error.error)?;
        if std::env::var_os("CLIPTIT_PYTHON").is_some() {
            self.notes.push(
                "CLIPTIT_PYTHON is set. It overrides the managed environment in later runs.".into(),
            );
        }
        self.engine.lock().helper_config.python_program = python;
        Ok(())
    }
}

fn winget_args(id: &str) -> Vec<OsString> {
    ["install", "--exact", "--id", id, "--disable-interactivity"]
        .map(OsString::from)
        .to_vec()
}

impl Engine {
    /// Install one dependency group. See `install_dependencies_cancellable`.
    pub fn install_dependencies(&self, feature: &str) -> Result<Value, CoreError> {
        self.install_dependencies_cancellable(feature, &AtomicBool::new(false))
    }

    /// Install one dependency group, then return the refreshed setup report
    /// with an added `install` summary. Package groups install into the
    /// managed Python 3.12 environment and select it for this and later runs.
    /// `tools` uses an installed package manager (uv, Homebrew, or winget).
    ///
    /// Setting `cancel`, or engine shutdown, stops the running step and its
    /// process group. Only one install runs at a time, and never beside jobs.
    pub fn install_dependencies_cancellable(
        &self,
        feature: &str,
        cancel: &AtomicBool,
    ) -> Result<Value, CoreError> {
        let feature = DependencyFeature::parse(feature)?;
        let config = {
            let mut state = self.lock();
            if state.jobs_shutdown || cancel.load(Ordering::Acquire) {
                return Err(cancelled());
            }
            if state.install_active {
                return Err(CoreError::new(
                    ErrorCode::Conflict,
                    "A dependency installation is already running",
                ));
            }
            if !state.controls.is_empty() {
                return Err(CoreError::new(
                    ErrorCode::Conflict,
                    format!(
                        "Wait for {} running job(s) to finish before installing dependencies.",
                        state.controls.len()
                    ),
                ));
            }
            state.install_active = true;
            state.helper_config.clone()
        };
        let _guard = InstallGuard(self);
        fs::create_dir_all(&config.managed_env_dir)?;
        // Keep this file in place. Removing it could detach an active lock
        // from the path used by another application process.
        let environment_lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(config.managed_env_dir.join(".install.lock"))?;
        match environment_lock.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                return Err(CoreError::new(
                    ErrorCode::Conflict,
                    "Another CliptIt process is installing dependencies in this environment. Wait for it to finish.",
                ));
            }
            Err(fs::TryLockError::Error(error)) => return Err(error.into()),
        }
        let _environment_lock = EnvironmentLock(environment_lock);
        let mut installer = Installer {
            engine: self,
            cancel,
            config,
            steps: Vec::new(),
            notes: Vec::new(),
            manual_steps: Vec::new(),
        };
        match feature {
            DependencyFeature::Tools => installer.install_tools(feature)?,
            _ => {
                let python = installer
                    .ensure_environment(feature)
                    .map_err(|error| installer.with_details(error, feature, "failed"))?;
                if let Some(extra) = feature.extra() {
                    installer.install_extra(feature, &python, extra)?;
                }
                installer
                    .select(python, feature)
                    .map_err(|error| installer.with_details(error, feature, "failed"))?;
            }
        }
        let status = if installer.manual_steps.is_empty() {
            "complete"
        } else {
            "incomplete"
        };
        let summary = installer.summary(feature, status);
        let mut report = match self.check_setup_cancellable(cancel) {
            Ok(mut report) => {
                report["setup_check"] = json!({"status":"succeeded"});
                report
            }
            Err(error) => {
                let status = if error
                    .details
                    .as_ref()
                    .is_some_and(|details| details["status"] == "cancelled")
                    || cancel.load(Ordering::Acquire)
                {
                    "cancelled"
                } else {
                    "failed"
                };
                json!({"format_version":1,"features":{},"setup_check":{"status":status,"error":error}})
            }
        };
        report["install"] = summary;
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn environment_lock_releases_before_inherited_handles_close() {
        let path = std::env::temp_dir().join(format!(
            "cliptit-env-lock-{}",
            crate::model::random_id().unwrap()
        ));
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        file.try_lock().unwrap();
        let inherited = file.try_clone().unwrap();
        drop(EnvironmentLock(file));
        let next = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        next.try_lock()
            .expect("finished install must release the lock even while a duplicate is open");
        next.unlock().unwrap();
        drop((next, inherited));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn an_optional_path_entry_cannot_invalidate_inherited_entries() {
        let config = HelperConfig {
            search_dirs: vec![PathBuf::from(if cfg!(windows) {
                "C:\\user;local"
            } else {
                "/tmp/user:local"
            })],
            ..HelperConfig::default()
        };
        let mut command = Command::new("unused");
        config.configure_search_path(&mut command).unwrap();
        let path = command
            .get_envs()
            .find(|(key, _)| *key == "PATH")
            .unwrap()
            .1
            .unwrap();
        let dirs: Vec<_> = std::env::split_paths(path).collect();
        assert!(!dirs.contains(&config.search_dirs[0]));
        if let Some(inherited) = std::env::var_os("PATH") {
            assert!(std::env::split_paths(&inherited).all(|dir| dirs.contains(&dir)));
        }
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_paths_are_displayable_in_reports_and_step_diagnostics() {
        use std::os::unix::ffi::OsStringExt;
        let root = std::env::temp_dir().join(OsString::from_vec(
            format!("cliptit-nonutf-{}-", crate::model::random_id().unwrap())
                .into_bytes()
                .into_iter()
                .chain([0xff])
                .collect(),
        ));
        let program = root.join("python");
        let config = HelperConfig {
            managed_env_dir: root.clone(),
            python_program: program.clone(),
            ..HelperConfig::default()
        };
        let engine = Engine::new(crate::Project::default()).with_helper_config(config.clone());
        let cancel = AtomicBool::new(false);
        let installer = Installer {
            engine: &engine,
            cancel: &cancel,
            config: config.clone(),
            steps: vec![],
            notes: vec![],
            manual_steps: vec![],
        };
        let facts = installer_status(&config, &json!({}));
        assert!(
            facts["environment"]["path"]
                .as_str()
                .unwrap()
                .contains('\u{fffd}')
        );
        assert!(
            installer.summary(DependencyFeature::Python, "complete")["selected_python"].is_string()
        );
        // APFS rejects these filenames. Linux also exercises the actual step.
        #[cfg(not(target_os = "macos"))]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut installer = installer;
            fs::create_dir(&root).unwrap();
            fs::write(&program, "#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
            installer
                .run("test", &program, &[], PROBE_TIMEOUT, true)
                .unwrap();
            assert!(
                installer.summary(DependencyFeature::Python, "complete")["steps"][0]["program"]
                    .as_str()
                    .unwrap()
                    .contains('\u{fffd}')
            );
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn selection_matches_visible_state_after_atomic_write_errors() {
        use std::os::unix::fs::PermissionsExt;
        for after_rename in [false, true] {
            let root = std::env::temp_dir().join(format!(
                "cliptit-select-{}",
                crate::model::random_id().unwrap()
            ));
            fs::create_dir(&root).unwrap();
            let program = root.join("python");
            fs::write(&program, "#!/bin/sh\necho 3.12.11\n").unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
            if !after_rename {
                fs::create_dir(root.join(STATE_FILE)).unwrap();
            }
            let config = HelperConfig {
                managed_env_dir: root.clone(),
                python_program: "old-python".into(),
                ..HelperConfig::default()
            };
            let engine = Engine::new(crate::Project::default()).with_helper_config(config.clone());
            let cancel = AtomicBool::new(false);
            let mut installer = Installer {
                engine: &engine,
                cancel: &cancel,
                config,
                steps: vec![],
                notes: vec![],
                manual_steps: vec![],
            };
            crate::persistence::fail_directory_sync(after_rename);
            let result = installer.select(program.clone(), DependencyFeature::Python);
            crate::persistence::fail_directory_sync(false);
            assert!(result.is_err());
            assert_eq!(
                engine.lock().helper_config.python_program,
                if after_rename {
                    program
                } else {
                    PathBuf::from("old-python")
                }
            );
            if after_rename {
                assert!(load_state(&root).unwrap().selected);
            }
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn groups_parse_and_reject_unknown_values() {
        for feature in DependencyFeature::ALL {
            assert_eq!(DependencyFeature::parse(feature.as_str()).unwrap(), feature);
        }
        let error = DependencyFeature::parse("everything").unwrap_err();
        assert_eq!(error.code, ErrorCode::Validation);
        assert!(error.message.contains("downloads"));
    }

    #[test]
    fn only_python_312_is_supported() {
        assert!(is_supported_python("3.12.11"));
        assert!(!is_supported_python("3.15.0"));
        assert!(!is_supported_python("3.1.2"));
        assert!(!is_supported_python("3.120.0"));
    }

    #[test]
    fn output_capture_keeps_a_bounded_tail_and_a_short_stdout_head() {
        let capture_state = Arc::new(Mutex::new(Capture::default()));
        let input = vec![b'x'; MAX_STEP_OUTPUT * 3];
        capture(&input[..], capture_state.clone(), true);
        let state = capture_state.lock().unwrap();
        assert_eq!(state.tail.len(), MAX_STEP_OUTPUT);
        assert_eq!(state.stdout_head.len(), MAX_STDOUT_HEAD);
        assert!(state.truncated);
    }
}
