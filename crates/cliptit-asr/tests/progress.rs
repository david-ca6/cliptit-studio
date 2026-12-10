use serde_json::Value;
use std::{fs, process::Command};

#[test]
fn cli_reports_indeterminate_model_loading_on_stderr_and_keeps_stdout_empty() {
    // Invalid local bytes exercise loading and failure without weights or network access.
    let directory =
        std::env::temp_dir().join(format!("cliptit-asr-progress-{}", std::process::id()));
    fs::create_dir_all(&directory).unwrap();
    let input = directory.join("source.wav");
    let model = directory.join("invalid.gguf");
    fs::write(&input, b"fixture").unwrap();
    fs::write(&model, b"invalid GGUF fixture").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_cliptit-asr"))
        .arg("--input")
        .arg(&input)
        .arg("--model")
        .arg(&model)
        .args([
            "--family",
            "parakeet",
            "--device",
            "cpu",
            "--source-id",
            "test-source",
        ])
        .arg("--output")
        .arg(directory.join("artifact.json"))
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(directory);
    assert!(!output.status.success());
    assert!(
        output.stdout.is_empty(),
        "stdout contained: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    let records: Vec<Value> = String::from_utf8_lossy(&output.stderr)
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let loading = records
        .iter()
        .find(|record| record["phase"] == "load_model")
        .expect("model load must report progress before the native loader runs");
    assert_eq!(loading["format_version"], 1);
    assert_eq!(loading["helper"], "cliptit-asr");
    assert_eq!(loading["event"], "progress");
    assert_eq!(loading["processed_ms"], Value::Null);
    assert_eq!(loading["chunks_processed"], 0);
}
