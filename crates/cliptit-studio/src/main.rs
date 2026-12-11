#![forbid(unsafe_code)]

mod cli;
#[cfg(feature = "gui")]
mod ui;

use anyhow::{Context, Result, bail};
use cliptit_core::{
    ApiServer, Engine, HelperConfig, JobStatus, ModelConfig, PreparationStatus, Project, Settings,
    default_settings_path,
};
use std::time::Duration;

struct ShutdownJobs(Engine);
impl Drop for ShutdownJobs {
    fn drop(&mut self) {
        if !self.0.shutdown_jobs() {
            eprintln!("Some analysis jobs did not stop within the shutdown deadline.");
        }
        // Keep unsaved work for the next session. A clean project removes the snapshot.
        match self.0.finish_recovery() {
            Ok(status) if status.written_revision.is_some() => eprintln!(
                "Unsaved project changes were kept for recovery: {}",
                status.path.unwrap_or_default()
            ),
            Ok(_) => {}
            Err(error) => eprintln!("{error}"),
        }
    }
}

fn app_data_dir(settings_path: &std::path::Path) -> &std::path::Path {
    settings_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."))
}

fn recovery_dir(settings_path: &std::path::Path) -> std::path::PathBuf {
    std::env::var_os("CLIPTIT_RECOVERY_DIR")
        .map(Into::into)
        .unwrap_or_else(|| app_data_dir(settings_path).join("recovery"))
}

fn main() {
    if let Err(error) = run() {
        eprintln!("cliptit-studio: {error:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let options = cli::Options::parse(std::env::args().skip(1))?;
    if options.help {
        println!("{}", cli::HELP);
        return Ok(());
    }
    let settings_path = options
        .settings
        .clone()
        .unwrap_or_else(default_settings_path);
    let settings = Settings::load(&settings_path).context("load settings")?;
    let project = if options.demo {
        Engine::demo().snapshot().project
    } else {
        Project::default()
    };
    let mut helpers = HelperConfig {
        managed_env_dir: std::env::var_os("CLIPTIT_PYTHON_ENV")
            .map(Into::into)
            .unwrap_or_else(|| app_data_dir(&settings_path).join("python")),
        ..HelperConfig::default()
    };
    // An explicit CLIPTIT_PYTHON wins over the environment saved by an install.
    if let Some(path) = std::env::var_os("CLIPTIT_PYTHON") {
        helpers.python_program = path.into();
    } else {
        helpers.apply_selected_environment();
    }
    if let Some(path) = std::env::var_os("CLIPTIT_HELPER") {
        helpers.script_path = path.into();
    }
    if let Some(path) = std::env::var_os("CLIPTIT_ASR") {
        helpers.native_asr_program = path.into();
    }
    if let Some(path) = std::env::var_os("CLIPTIT_JOB_DIR") {
        helpers.work_dir = path.into();
    }
    // Models live in the app data folder. CLIPTIT_MODEL_DIRS adds search roots.
    let models = ModelConfig {
        app_dir: Some(app_data_dir(&settings_path).to_path_buf()),
        extra_roots: std::env::var_os("CLIPTIT_MODEL_DIRS")
            .map(|dirs| std::env::split_paths(&dirs).collect())
            .unwrap_or_default(),
        skip_shared_roots: false,
    };
    let engine = Engine::with_settings(project, settings)
        .with_helper_config(helpers)
        .with_model_config(models);
    let mut startup_error = None;
    if let Err(error) = engine.enable_recovery(recovery_dir(&settings_path)) {
        let message = format!("Crash recovery is unavailable: {error}");
        eprintln!("{message}");
        startup_error = Some(message);
    }
    let _shutdown = ShutdownJobs(engine.clone());
    if options.doctor {
        let report = engine.execute_json(serde_json::json!({"command":"check_setup"}))?;
        println!("{}", serde_json::to_string(&report)?);
        return Ok(());
    }
    let (signal_tx, signal_rx) = std::sync::mpsc::channel();
    if options.headless || options.wait {
        ctrlc::set_handler(move || {
            let _ = signal_tx.send(());
        })?;
    }
    if options.demo {
        engine.execute_json(serde_json::json!({"command":"seek","position_ms":342_000}))?;
    }
    if let Some(path) = &options.project {
        engine.execute_json(serde_json::json!({"command":"load_project", "path":path}))?;
    }
    if let Some(command) = &options.command {
        let value: serde_json::Value =
            serde_json::from_str(command).context("--command must contain a JSON command")?;
        let name = value
            .get("command")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();
        // Preparations live in the process that started them. A new batch
        // process has none to retry, and it never restores an old source.
        if name == "retry_preparation" {
            bail!(
                "retry_preparation works only in the process that started the preparation (the API server or the app). In batch mode, run prepare_source again with the same link; completed results are reused."
            );
        }
        let background = matches!(name.as_str(), "start_job" | "prepare_source");
        if options.wait && !background {
            bail!("--wait requires a start_job or prepare_source command");
        }
        if background && !options.wait && !options.scripting_api {
            bail!(
                "a one-shot {name} requires --wait, or --scripting-api to keep the process running"
            );
        }
        let mut result = engine.execute_json(value)?;
        if options.wait && name != "start_job" {
            let id = result["preparation_id"]
                .as_str()
                .context("--wait requires a preparation id")?
                .to_string();
            let mut last = String::new();
            loop {
                let preparation = engine
                    .status()
                    .preparations
                    .into_iter()
                    .find(|preparation| preparation.id == id)
                    .context("preparation disappeared")?;
                // Report stage changes on stderr so scripts can follow progress.
                let line = preparation
                    .stages
                    .iter()
                    .map(|stage| format!("{:?}={:?}", stage.stage, stage.status))
                    .collect::<Vec<_>>()
                    .join(" ");
                if line != last {
                    eprintln!("prepare {id}: {line}");
                    last = line;
                }
                if preparation.status.finished() {
                    result = serde_json::to_value(&preparation)?;
                    if !matches!(
                        preparation.status,
                        PreparationStatus::Succeeded | PreparationStatus::Partial
                    ) {
                        println!("{}", serde_json::to_string(&result)?);
                        bail!(
                            "preparation {id} ended as {:?}: {}",
                            preparation.status,
                            preparation.message
                        );
                    }
                    break;
                }
                if signal_rx.recv_timeout(Duration::from_millis(200)).is_ok() {
                    let _ = engine
                        .execute_json(serde_json::json!({"command":"cancel_preparation","id":id}));
                    bail!("interrupted");
                }
            }
        } else if options.wait {
            let id = result["job_id"]
                .as_str()
                .context("--wait requires a start_job command")?
                .to_string();
            loop {
                let job = engine
                    .status()
                    .jobs
                    .into_iter()
                    .find(|job| job.id == id)
                    .context("job disappeared")?;
                if !matches!(job.status, JobStatus::Queued | JobStatus::Running) {
                    if job.status != JobStatus::Succeeded {
                        bail!(
                            "job {}: {}",
                            id,
                            job.error
                                .map(|error| error.to_string())
                                .unwrap_or_else(|| format!("{:?}", job.status))
                        );
                    }
                    result = serde_json::to_value(job)?;
                    break;
                }
                if signal_rx.recv_timeout(Duration::from_millis(100)).is_ok() {
                    bail!("interrupted");
                }
            }
        }
        if engine.status().settings != Settings::load(&settings_path)? {
            engine.status().settings.save(&settings_path)?;
        }
        if let Some(path) = &options.save {
            let saved =
                engine.execute_json(serde_json::json!({"command":"save_project","path":path}))?;
            result = serde_json::json!({"result":result,"saved_project":saved["path"]});
        }
        println!("{}", serde_json::to_string(&result)?);
        if !options.scripting_api {
            return Ok(());
        }
    }
    let api_enabled = options.scripting_api || engine.snapshot().settings.scripting_api_enabled;
    if options.headless && !api_enabled {
        bail!("--headless requires --scripting-api, an enabled API setting, or --command");
    }
    let server = if api_enabled {
        let port = options
            .api_port
            .unwrap_or(engine.snapshot().settings.scripting_api_port);
        match ApiServer::start(engine.clone(), port) {
            Ok(server) => {
                println!("{}", serde_json::to_string(server.discovery())?);
                Some(server)
            }
            Err(error) if !options.headless && !options.scripting_api => {
                let message = format!("Scripting API did not start: {error}");
                eprintln!("{message}");
                startup_error = Some(message);
                None
            }
            Err(error) => return Err(error.into()),
        }
    } else {
        None
    };

    if options.headless {
        eprintln!("CliptIt Studio headless. Press Ctrl+C to stop.");
        let orphaned = engine
            .recovery_entries()
            .unwrap_or_default()
            .into_iter()
            .filter(|entry| !entry.owner_active)
            .count();
        if orphaned > 0 {
            eprintln!(
                "{orphaned} recovery snapshot(s) found. Use list_recovery and recover_project or discard_recovery."
            );
        }
        let mut saved = engine.status().settings;
        let mut server = server;
        loop {
            if signal_rx.recv_timeout(Duration::from_millis(120)).is_ok() {
                break;
            }
            let settings = engine.status().settings;
            if settings != saved {
                settings.save(&settings_path)?;
                if settings.scripting_api_enabled != saved.scripting_api_enabled
                    && settings.scripting_api_enabled != server.is_some()
                {
                    server = None;
                    if settings.scripting_api_enabled {
                        let started =
                            ApiServer::start(engine.clone(), settings.scripting_api_port)?;
                        println!("{}", serde_json::to_string(started.discovery())?);
                        server = Some(started);
                    }
                }
                saved = settings;
            }
        }
        drop(server);
        return Ok(());
    }
    #[cfg(feature = "gui")]
    {
        ui::run(engine.clone(), server, settings_path, startup_error);
        Ok(())
    }
    #[cfg(not(feature = "gui"))]
    {
        let _ = startup_error;
        bail!("this build has no UI; use --headless --scripting-api or --command");
    }
}
