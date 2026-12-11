use crate::{CoreError, Engine, ErrorCode, jobs::terminate_helper};
use serde_json::Value;
use std::{
    io::Read,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

impl Engine {
    /// Check the selected helper environment without loading inference libraries.
    pub fn check_setup(&self) -> Result<Value, CoreError> {
        self.check_setup_cancellable(&AtomicBool::new(false))
    }

    /// Run the same bounded check, but stop early when `cancel` is set or the
    /// engine shuts down its helpers. A stopped check kills its isolated helper
    /// group, including descendants that hold the report pipes, and returns an
    /// error. The result shape does not change.
    pub fn check_setup_cancellable(&self, cancel: &AtomicBool) -> Result<Value, CoreError> {
        let stopped = || cancel.load(Ordering::Acquire) || self.lock().jobs_shutdown;
        let config = self.lock().helper_config.clone();
        if stopped() {
            return Err(cancelled());
        }
        let mut command = Command::new(&config.python_program);
        config.configure_search_path(&mut command)?;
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
                format!("Cannot start the setup check with {}: {error}. Install the \"python\" dependency group to create a managed Python 3.12 environment, or select one with CLIPTIT_PYTHON.", config.python_program.display()),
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
                Ok(None) if stopped() => {
                    // The doctor is read-only, so skip the graceful grace period.
                    kill_group(&mut child);
                    let _ = child.wait();
                    break Err(cancelled());
                }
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
        kill_process_group(child.id());
        // Return a timeout or cancellation now. The readers stop at EOF.
        let status = status?;
        let output = output_rx.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        let errors = errors_rx.recv_timeout(deadline.saturating_duration_since(Instant::now()));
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
        let mut report: Value = serde_json::from_slice(&output)?;
        if report["format_version"] != 1 || !report["features"].is_object() {
            return Err(CoreError::validation(
                "The helper returned an invalid setup report",
            ));
        }
        report["installer"] = crate::install::installer_status(&config, &report);
        Ok(report)
    }
}

/// Result of running a single short-lived external command with process-group
/// cleanup, bounded stdout/stderr capture, timeout, and cancellation.
#[derive(Debug)]
pub enum BoundedCommandOutcome {
    Completed {
        status: std::process::ExitStatus,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    Cancelled,
    TimedOut,
    SpawnError(std::io::Error),
}

enum PipeWaitResult {
    Data(Vec<u8>),
    Cancelled,
    TimedOut,
}

/// Run an isolated command with bounded stdout/stderr pipes, a wall-clock
/// deadline, and active cancellation polling both before and after the direct
/// child exits. On Unix, runs the command in its own process group and kills
/// that group on exit, timeout, or cancellation so descendants cannot keep
/// output pipes open.
pub fn run_bounded_command(
    mut command: Command,
    timeout: Duration,
    poll_interval: Duration,
    max_stdout: usize,
    max_stderr: usize,
    cancelled: &dyn Fn() -> bool,
) -> BoundedCommandOutcome {
    if cancelled() {
        return BoundedCommandOutcome::Cancelled;
    }
    let poll_interval = poll_interval.max(Duration::from_millis(1));
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return BoundedCommandOutcome::SpawnError(error),
    };
    let child_pid = child.id();
    let (out_tx, out_rx) = mpsc::channel();
    let (err_tx, err_rx) = mpsc::channel();
    let out_handle = child.stdout.take().map(|pipe| {
        thread::spawn(move || {
            let _ = out_tx.send(read_bounded_limit(pipe, max_stdout));
        })
    });
    let err_handle = child.stderr.take().map(|pipe| {
        thread::spawn(move || {
            let _ = err_tx.send(read_bounded_limit(pipe, max_stderr));
        })
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        if cancelled() {
            kill_group(&mut child);
            let _ = child.wait();
            return BoundedCommandOutcome::Cancelled;
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    kill_group(&mut child);
                    let _ = child.wait();
                    return BoundedCommandOutcome::TimedOut;
                };
                if remaining.is_zero() {
                    kill_group(&mut child);
                    let _ = child.wait();
                    return BoundedCommandOutcome::TimedOut;
                }
                thread::sleep(poll_interval.min(remaining));
            }
            Err(error) => {
                kill_group(&mut child);
                let _ = child.wait();
                return BoundedCommandOutcome::SpawnError(error);
            }
        }
    };

    // A launcher can exit while descendants still hold stdout or stderr.
    // Kill the isolated process group now so in-group descendants close their
    // pipe ends promptly instead of stalling output collection or shutdown.
    kill_process_group(child_pid);

    if cancelled() {
        return BoundedCommandOutcome::Cancelled;
    }

    let stdout = if out_handle.is_some() {
        match wait_for_pipe_output(&out_rx, deadline, poll_interval, cancelled) {
            PipeWaitResult::Data(bytes) => bytes,
            PipeWaitResult::Cancelled => {
                kill_process_group(child_pid);
                return BoundedCommandOutcome::Cancelled;
            }
            PipeWaitResult::TimedOut => {
                kill_process_group(child_pid);
                return BoundedCommandOutcome::TimedOut;
            }
        }
    } else {
        Vec::new()
    };
    let stderr = if err_handle.is_some() {
        match wait_for_pipe_output(&err_rx, deadline, poll_interval, cancelled) {
            PipeWaitResult::Data(bytes) => bytes,
            PipeWaitResult::Cancelled => {
                kill_process_group(child_pid);
                return BoundedCommandOutcome::Cancelled;
            }
            PipeWaitResult::TimedOut => {
                kill_process_group(child_pid);
                return BoundedCommandOutcome::TimedOut;
            }
        }
    } else {
        Vec::new()
    };

    if let Some(handle) = out_handle {
        let _ = handle.join();
    }
    if let Some(handle) = err_handle {
        let _ = handle.join();
    }

    BoundedCommandOutcome::Completed {
        status,
        stdout,
        stderr,
    }
}

fn wait_for_pipe_output(
    rx: &mpsc::Receiver<Vec<u8>>,
    deadline: Instant,
    poll_interval: Duration,
    cancelled: &dyn Fn() -> bool,
) -> PipeWaitResult {
    loop {
        match rx.try_recv() {
            Ok(bytes) => return PipeWaitResult::Data(bytes),
            Err(mpsc::TryRecvError::Disconnected) => return PipeWaitResult::Data(Vec::new()),
            Err(mpsc::TryRecvError::Empty) => {}
        }
        if cancelled() {
            return PipeWaitResult::Cancelled;
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return PipeWaitResult::TimedOut;
        };
        if remaining.is_zero() {
            return PipeWaitResult::TimedOut;
        }
        match rx.recv_timeout(poll_interval.min(remaining)) {
            Ok(bytes) => return PipeWaitResult::Data(bytes),
            Err(mpsc::RecvTimeoutError::Disconnected) => return PipeWaitResult::Data(Vec::new()),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

fn cancelled() -> CoreError {
    CoreError::new(ErrorCode::Io, "The setup check was cancelled")
}

fn kill_process_group(pid: u32) {
    #[cfg(unix)]
    if let Ok(pgid) = libc::pid_t::try_from(pid)
        && pgid > 0
    {
        // SAFETY: callers created an isolated process group with PGID == pid
        // via CommandExt::process_group(0), so -pgid targets only that child
        // and its descendants.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
}

fn kill_group(child: &mut std::process::Child) {
    kill_process_group(child.id());
    let _ = child.kill();
}

fn read_bounded(reader: impl Read) -> Vec<u8> {
    read_bounded_limit(reader, 64 * 1024 + 1)
}

fn read_bounded_limit(reader: impl Read, limit: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    let _ = reader.take(limit as u64).read_to_end(&mut bytes);
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn wait_for_pipe_output_honors_timeout_when_pipe_stays_open() {
        let (_tx, rx) = mpsc::channel::<Vec<u8>>();
        let started = Instant::now();
        let result = wait_for_pipe_output(
            &rx,
            started + Duration::from_millis(60),
            Duration::from_millis(10),
            &|| false,
        );
        assert!(matches!(result, PipeWaitResult::TimedOut));
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "pipe timeout took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn wait_for_pipe_output_honors_cancellation_when_pipe_stays_open() {
        let (_tx, rx) = mpsc::channel::<Vec<u8>>();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = cancel.clone();
        let trigger = thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            cancel_bg.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let result = wait_for_pipe_output(
            &rx,
            started + Duration::from_secs(5),
            Duration::from_millis(10),
            &|| cancel.load(Ordering::Acquire),
        );
        trigger.join().unwrap();
        assert!(matches!(result, PipeWaitResult::Cancelled));
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "pipe cancellation took {:?}",
            started.elapsed()
        );
    }
}
