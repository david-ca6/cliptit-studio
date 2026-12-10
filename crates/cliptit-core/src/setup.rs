use crate::{CoreError, Engine, ErrorCode, jobs::terminate_helper};
use serde_json::Value;
use std::{
    io::Read,
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

impl Engine {
    /// Check the selected helper environment without loading inference libraries.
    pub fn check_setup(&self) -> Result<Value, CoreError> {
        let config = self.lock().helper_config.clone();
        let mut command = Command::new(&config.python_program);
        command
            .arg(&config.script_path)
            .arg("doctor")
            .arg("--native-asr")
            .arg(&config.native_asr_program)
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
                format!("Cannot start the setup check with {}: {error}. Select a Python 3.12 environment with CLIPTIT_PYTHON.", config.python_program.display()),
            )
        })?;
        let stdout = child.stdout.take().expect("Setup stdout pipe");
        let stderr = child.stderr.take().expect("Setup stderr pipe");
        // Cap both streams even if the selected executable is not our helper.
        let deadline = Instant::now() + Duration::from_secs(5);
        let (output_tx, output_rx) = mpsc::channel();
        let (errors_tx, errors_rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = output_tx.send(read_bounded(stdout));
        });
        thread::spawn(move || {
            let _ = errors_tx.send(read_bounded(stderr));
        });
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                result => {
                    terminate_helper(&mut child);
                    let _ = child.wait();
                    break Err(match result {
                        Err(error) => CoreError::from(error),
                        _ => CoreError::new(ErrorCode::Io, "The setup check timed out"),
                    });
                }
            }
        };
        #[cfg(unix)]
        // A wrapper can exit while descendants still hold its output pipes.
        // This group was created for this check; no editor process shares it.
        unsafe {
            libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
        }
        let output = output_rx.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        let errors = errors_rx.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        let status = status?;
        let output = output
            .map_err(|_| CoreError::new(ErrorCode::Io, "The setup check output timed out"))?;
        let errors = errors
            .map_err(|_| CoreError::new(ErrorCode::Io, "The setup check diagnostics timed out"))?;
        if !status.success() {
            return Err(CoreError::new(
                ErrorCode::Io,
                format!(
                    "Setup check failed ({status}): {}",
                    String::from_utf8_lossy(&errors).trim()
                ),
            ));
        }
        if output.len() > 64 * 1024 {
            return Err(CoreError::validation("The setup report exceeds 64 KiB"));
        }
        let report: Value = serde_json::from_slice(&output)?;
        if report["format_version"] != 1 || !report["features"].is_object() {
            return Err(CoreError::validation(
                "The helper returned an invalid setup report",
            ));
        }
        Ok(report)
    }
}

fn read_bounded(reader: impl Read) -> Vec<u8> {
    let mut bytes = Vec::new();
    let _ = reader.take(64 * 1024 + 1).read_to_end(&mut bytes);
    bytes
}
