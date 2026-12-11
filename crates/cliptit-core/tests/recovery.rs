use cliptit_core::*;
use serde_json::{Value, json};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TestDir(PathBuf);
impl TestDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "cliptit-recovery-test-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}
impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn source() -> Project {
    Project {
        id: "source-a".into(),
        title: "Recovery source".into(),
        duration_ms: 10_000,
        ..Project::default()
    }
}

fn recovering_engine(dir: &TestDir) -> Engine {
    let engine = Engine::new(source());
    engine.enable_recovery(dir.path("recovery")).unwrap();
    engine
}

fn snapshots(dir: &TestDir) -> Vec<PathBuf> {
    let mut paths: Vec<_> = fs::read_dir(dir.path("recovery"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.to_string_lossy().ends_with(".recovery.json"))
        .collect();
    paths.sort();
    paths
}

fn unsaved_conflict(result: Result<Value, CoreError>) {
    let error = result.expect_err("replacement must need an explicit policy");
    assert_eq!(error.code, ErrorCode::Conflict);
    assert_eq!(error.details.unwrap()["reason"], "unsaved_work");
}

fn wait_job(engine: &Engine, id: &str) -> Job {
    let deadline = Instant::now() + Duration::from_secs(10);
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
        assert!(Instant::now() < deadline, "job did not finish");
        thread::sleep(Duration::from_millis(20));
    }
}

fn helper_engine(dir: &TestDir, script: &str) -> Engine {
    let path = dir.path("helper.py");
    fs::write(&path, script).unwrap();
    let engine = Engine::new(source()).with_helper_config(HelperConfig {
        python_program: "python3".into(),
        script_path: path,
        work_dir: dir.path("jobs"),
        ..HelperConfig::default()
    });
    engine.enable_recovery(dir.path("recovery")).unwrap();
    engine
}

const TRANSCRIPT_HELPER: &str = r#"import argparse,json,pathlib
p=argparse.ArgumentParser();p.add_argument('operation');p.add_argument('--request');p.add_argument('--output');a=p.parse_args()
r=json.loads(pathlib.Path(a.request).read_text())
words=[{'text':'kept','start_ms':1237,'end_ms':1501},{'text':'timing','start_ms':1502,'end_ms':1999}]
pathlib.Path(a.output).write_text(json.dumps({'format_version':1,'kind':'transcript','source_id':r['source_id'],'data':{'spans':[{'id':'t0','start_ms':1237,'end_ms':1999,'text':'kept timing','words':words}],'provenance':{'model_id':'test-model','runtime':'test'}}}))
"#;

#[test]
fn normal_save_clears_dirty_state_and_removes_the_snapshot() {
    let dir = TestDir::new();
    let engine = recovering_engine(&dir);
    assert!(!engine.status().dirty);
    engine
        .execute_json(json!({"command":"add_marker","start_ms":1000,"end_ms":2000,"label":"Keep"}))
        .unwrap();
    assert!(engine.status().dirty);
    let written = engine.flush_recovery().unwrap();
    assert!(written.written_revision.is_some());
    assert_eq!(snapshots(&dir).len(), 1);

    let project_path = dir.path("saved.cliptit.json");
    let saved = engine
        .execute_json(json!({"command":"save_project","path":project_path}))
        .unwrap();
    assert_eq!(saved["dirty"], false);
    let status = engine.status();
    assert!(!status.dirty);
    assert_eq!(status.project_path.as_deref(), project_path.to_str());
    assert_eq!(engine.flush_recovery().unwrap().written_revision, None);
    assert!(snapshots(&dir).is_empty());

    // Later edits stay in recovery only. The saved file changes on explicit save.
    let before = fs::read(&project_path).unwrap();
    engine
        .execute_json(json!({"command":"add_marker","start_ms":3000,"end_ms":4000,"label":"Later"}))
        .unwrap();
    engine.flush_recovery().unwrap();
    assert_eq!(fs::read(&project_path).unwrap(), before);
    assert_eq!(snapshots(&dir).len(), 1);
    assert!(engine.status().dirty);
}

#[test]
fn clean_exit_removes_its_lock_and_listing_keeps_lock_only_files() {
    let dir = TestDir::new();
    let files = || fs::read_dir(dir.path("recovery")).unwrap().count();
    let clean = recovering_engine(&dir);
    clean.finish_recovery().unwrap();
    assert_eq!(files(), 0);
    // A session that ended without cleanup leaves an unlocked lock file.
    // Listing cannot tell it from a starting owner, so the file stays inert.
    let stale = dir
        .path("recovery")
        .join("0123456789abcdef0123456789abcdef.lock");
    fs::write(&stale, b"").unwrap();
    let observer = recovering_engine(&dir);
    assert!(observer.recovery_entries().unwrap().is_empty());
    assert!(stale.exists());
    assert_eq!(files(), 2);
}

#[test]
fn listing_never_detaches_a_lock_that_its_owner_has_not_locked_yet() {
    let dir = TestDir::new();
    let session = "0123456789abcdef0123456789abcdef";
    let recovery = dir.path("recovery");
    let observer = recovering_engine(&dir);

    // A starting owner publishes its lock file before it locks it.
    let lock_path = recovery.join(format!("{session}.lock"));
    let owner = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&lock_path)
        .unwrap();
    assert!(observer.recovery_entries().unwrap().is_empty());
    assert!(lock_path.exists());
    owner.try_lock().unwrap();

    // The owner then writes a snapshot. Copy a real one from another session.
    let other = TestDir::new();
    let writer = recovering_engine(&other);
    writer
        .execute_json(json!({"command":"add_marker","start_ms":1000,"end_ms":2000,"label":"Owned"}))
        .unwrap();
    writer.flush_recovery().unwrap();
    let snapshot = recovery.join(format!("{session}.recovery.json"));
    fs::copy(writer.recovery_status().path.unwrap(), &snapshot).unwrap();

    // The path that others check still leads to the owner's locked file.
    let entries = observer.recovery_entries().unwrap();
    assert_eq!(entries.len(), 1);
    assert!(entries[0].owner_active);
    for command in ["recover_project", "discard_recovery"] {
        let error = observer
            .execute_json(json!({"command":command,"session_id":session}))
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Conflict);
    }
    assert!(snapshot.exists());
    assert!(!observer.status().dirty);

    // After the owner ends, its snapshot is an orphan that can be recovered.
    drop(owner);
    assert!(!observer.recovery_entries().unwrap()[0].owner_active);
    let result = observer
        .execute_json(json!({"command":"recover_project","session_id":session}))
        .unwrap();
    assert_eq!(result["orphan_removed"], true);
    assert_eq!(observer.snapshot().project.markers[0].label, "Owned");
    assert!(!snapshot.exists());
    assert!(!lock_path.exists());
}

#[test]
fn transport_and_view_commands_do_not_dirty_or_write() {
    let dir = TestDir::new();
    let engine = recovering_engine(&dir);
    for position_ms in (0..10_000).step_by(250) {
        engine
            .execute_json(json!({"command":"seek","position_ms":position_ms}))
            .unwrap();
        engine
            .execute_json(json!({"command":"sync_position","position_ms":position_ms}))
            .unwrap();
    }
    engine
        .execute_json(json!({"command":"set_zoom","start_ms":0,"end_ms":5000}))
        .unwrap();
    engine
        .execute_json(json!({"command":"set_chat_delay","delay_ms":500}))
        .unwrap();
    thread::sleep(Duration::from_millis(700));
    let status = engine.status();
    assert!(!status.dirty);
    assert_eq!(status.recovery.write_count, 0);
    assert!(snapshots(&dir).is_empty());
}

#[test]
fn background_writer_coalesces_project_edits() {
    let dir = TestDir::new();
    let engine = recovering_engine(&dir);
    for index in 0..20 {
        engine
            .execute_json(json!({"command":"add_marker","start_ms":index * 100,"end_ms":index * 100 + 50,"label":"Burst"}))
            .unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while engine.status().recovery.written_revision != Some(engine.status().project_revision) {
        assert!(Instant::now() < deadline, "writer did not catch up");
        thread::sleep(Duration::from_millis(25));
    }
    assert!(engine.status().recovery.write_count <= 2);
}

#[test]
fn unsaved_work_blocks_replacement_without_an_explicit_policy() {
    let dir = TestDir::new();
    let engine = recovering_engine(&dir);
    let saved = dir.path("other.cliptit.json");
    source().save(&saved).unwrap();
    let media = dir.path("media.mp4");
    fs::write(&media, b"media").unwrap();
    engine
        .execute_json(json!({"command":"add_marker","start_ms":1000,"end_ms":2000,"label":"Keep"}))
        .unwrap();
    let before = engine.snapshot();

    unsaved_conflict(engine.execute_json(json!({"command":"new_project"})));
    unsaved_conflict(engine.execute_json(json!({"command":"load_demo"})));
    unsaved_conflict(engine.execute_json(json!({"command":"load_project","path":saved})));
    unsaved_conflict(
        engine.execute_json(json!({"command":"import_project","project":Project::default()})),
    );
    unsaved_conflict(
        engine.execute_json(json!({"command":"import_media","path":media,"duration_ms":5000})),
    );
    unsaved_conflict(engine.execute_json(
        json!({"command":"start_job","request":{"operation":"probe_media","input_path":media}}),
    ));
    let after = engine.snapshot();
    assert_eq!(after.project, before.project);
    assert!(after.dirty && after.jobs.is_empty());

    engine
        .execute_json(json!({"command":"load_project","path":saved,"discard_unsaved":true}))
        .unwrap();
    let loaded = engine.status();
    assert!(!loaded.dirty);
    assert_eq!(loaded.project_path.as_deref(), saved.to_str());
    // A clean project needs no policy, and the explicit discard removed recovery data.
    engine.execute_json(json!({"command":"load_demo"})).unwrap();
    assert!(!engine.status().dirty);
    engine.flush_recovery().unwrap();
    assert!(snapshots(&dir).is_empty());
}

#[test]
fn successful_job_result_survives_a_crash_and_recovers_with_original_timing() {
    let dir = TestDir::new();
    let engine = helper_engine(&dir, TRANSCRIPT_HELPER);
    let mut request = JobRequest::new(HelperOperation::Transcribe);
    request.input_path = Some("source.mp4".into());
    let id = engine.execute(Command::StartJob { request }).unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let job = wait_job(&engine, &id);
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
    assert!(engine.status().dirty);
    // Observing success must imply durable recovery. Do not explicitly flush:
    // a crash at this point used to lose the source ID and completed result.
    assert_eq!(snapshots(&dir).len(), 1);
    let artifact_path = job.artifact_path.unwrap();

    // While the owner runs, another session must not take its snapshot.
    let observer = Engine::new(Project::default());
    observer.enable_recovery(dir.path("recovery")).unwrap();
    let entries = observer.recovery_entries().unwrap();
    assert_eq!(entries.len(), 1);
    assert!(entries[0].owner_active);
    let session_id = entries[0].session_id.clone();
    let refused = observer
        .execute_json(json!({"command":"recover_project","session_id":session_id}))
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::Conflict);

    // Dropping the engine without saving releases its lock, as a crash does.
    drop(engine);
    let entries = observer.recovery_entries().unwrap();
    let entry = &entries[0];
    assert!(!entry.owner_active && entry.error.is_none());
    assert_eq!(entry.source_id, "source-a");
    assert_eq!(entry.title, "Recovery source");
    assert_eq!(entry.artifacts.len(), 1);
    assert_eq!(entry.artifacts[0].job_id, id);
    assert_eq!(entry.artifacts[0].source_id, "source-a");
    assert_eq!(entry.artifacts[0].operation, HelperOperation::Transcribe);
    assert_eq!(entry.artifacts[0].artifact_path, artifact_path);
    assert!(PathBuf::from(&artifact_path).is_file());

    let result = observer
        .execute_json(json!({"command":"recover_project","session_id":session_id}))
        .unwrap();
    assert_eq!(result["orphan_removed"], true);
    let snapshot = observer.snapshot();
    assert!(snapshot.dirty);
    assert_eq!(snapshot.project.id, "source-a");
    let words = &snapshot.project.transcript[0].words;
    assert_eq!((words[0].start_ms, words[0].end_ms), (1_237, 1_501));
    assert_eq!((words[1].start_ms, words[1].end_ms), (1_502, 1_999));
    assert_eq!(
        snapshot.project.transcript_provenance.unwrap().model_id,
        "test-model"
    );
    // The recovered copy is now this session's own snapshot, artifacts included.
    assert!(observer.recovery_entries().unwrap().is_empty());
    let own = snapshots(&dir);
    assert_eq!(own.len(), 1);
    let stored: Value = serde_json::from_slice(&fs::read(&own[0]).unwrap()).unwrap();
    assert_eq!(stored["format_version"], RECOVERY_FORMAT_VERSION);
    assert_eq!(stored["artifacts"][0]["job_id"], id.as_str());
    assert_eq!(
        stored["project"]["transcript"][0]["words"][0]["start_ms"],
        1_237
    );
}

#[test]
fn empty_chat_completion_checkpoints_metadata_without_changing_the_project() {
    let dir = TestDir::new();
    let script = r#"import argparse,json,pathlib,sys
p=argparse.ArgumentParser();p.add_argument('operation');p.add_argument('--request');p.add_argument('--output');a=p.parse_args()
r=json.loads(pathlib.Path(a.request).read_text())
print(json.dumps(dict(format_version=1,helper='ClipTit helper',event='progress',phase='chat',messages=0)),file=sys.stderr,flush=True)
pathlib.Path(a.output).write_text(json.dumps(dict(format_version=1,kind='chat',source_id=r['source_id'],data=dict(chat=[],availability='empty_or_unavailable'))))
"#;
    let engine = helper_engine(&dir, script);
    // Keep one completed job from the previous source in session history.
    let mut prior_request = JobRequest::new(HelperOperation::DownloadChat);
    prior_request.url = Some("https://www.twitch.tv/videos/123".into());
    let prior_id = engine
        .execute(Command::StartJob {
            request: prior_request,
        })
        .unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(wait_job(&engine, &prior_id).status, JobStatus::Succeeded);
    let mut project = source();
    project.id = "source-b".into();
    project.chat.push(ChatMessage {
        id: "keep".into(),
        author: "viewer".into(),
        author_id: None,
        author_name: None,
        text: "Keep this message".into(),
        time_ms: 1234,
    });
    engine
        .execute(Command::ImportProject {
            project: Box::new(project),
            discard_unsaved: false,
        })
        .unwrap();
    engine.flush_recovery().unwrap();
    let stored: Value = serde_json::from_slice(&fs::read(&snapshots(&dir)[0]).unwrap()).unwrap();
    assert!(stored["artifacts"].as_array().unwrap().is_empty());
    let writes = engine.recovery_status().write_count;
    engine.flush_recovery().unwrap();
    assert_eq!(engine.recovery_status().write_count, writes);
    let before = engine.snapshot();
    let mut request = JobRequest::new(HelperOperation::DownloadChat);
    request.url = Some("https://www.twitch.tv/videos/123".into());
    let id = engine.execute(Command::StartJob { request }).unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let job = wait_job(&engine, &id);
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
    assert!(job.chat_result.unwrap().existing_chat_preserved);
    let after = engine.snapshot();
    assert_eq!(after.project, before.project);
    assert_eq!(after.project_revision, before.project_revision);
    let stored: Value = serde_json::from_slice(&fs::read(&snapshots(&dir)[0]).unwrap()).unwrap();
    assert_eq!(stored["project_revision"], before.project_revision);
    assert_eq!(stored["project"]["chat"][0]["time_ms"], 1234);
    assert_eq!(stored["artifacts"][0]["job_id"], id);
    assert_eq!(stored["artifacts"].as_array().unwrap().len(), 1);
    assert_eq!(stored["artifacts"][0]["source_id"], "source-b");
    assert!(engine.shutdown_jobs());
}

#[test]
fn completed_media_job_checkpoints_its_new_source_identity_before_success() {
    let dir = TestDir::new();
    let script = r#"import argparse,json,pathlib
p=argparse.ArgumentParser();p.add_argument('operation');p.add_argument('--request');p.add_argument('--output');a=p.parse_args()
r=json.loads(pathlib.Path(a.request).read_text()); media=pathlib.Path(r['output_dir'])/'media.mp4';media.write_bytes(b'test media')
pathlib.Path(a.output).write_text(json.dumps({'format_version':1,'kind':'media','source_id':r['source_id'],'data':{'media_path':str(media),'duration_ms':3000}}))
"#;
    let engine = helper_engine(&dir, script);
    let mut request = JobRequest::new(HelperOperation::ProbeMedia);
    request.input_path = Some("source.mp4".into());
    let id = engine.execute(Command::StartJob { request }).unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_string();
    let job = wait_job(&engine, &id);
    assert_eq!(job.status, JobStatus::Succeeded, "{job:?}");
    let stored: Value = serde_json::from_slice(&fs::read(&snapshots(&dir)[0]).unwrap()).unwrap();
    let project = engine.snapshot().project;
    assert_ne!(project.id, "source-a");
    assert_eq!(stored["project"]["id"], project.id);
    assert_eq!(stored["project"]["duration_ms"], 3000);
    assert_eq!(stored["artifacts"][0]["job_id"], id);
    assert!(engine.shutdown_jobs());
}

#[test]
fn failed_terminal_checkpoint_reports_failure_and_retains_the_imported_result() {
    let dir = TestDir::new();
    let engine = helper_engine(&dir, TRANSCRIPT_HELPER);
    fs::remove_dir_all(dir.path("recovery")).unwrap();
    fs::write(dir.path("recovery"), b"not a directory").unwrap();
    let mut request = JobRequest::new(HelperOperation::Transcribe);
    request.input_path = Some("source.mp4".into());
    let id = engine.execute(Command::StartJob { request }).unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_string();
    let job = wait_job(&engine, &id);
    assert_eq!(job.status, JobStatus::Failed, "{job:?}");
    assert!(
        job.error
            .unwrap()
            .message
            .contains("recovery checkpoint failed")
    );
    let state = engine.snapshot();
    assert!(state.dirty && state.recovery.error.is_some());
    assert_eq!(state.project.transcript[0].words[0].start_ms, 1237);
    assert!(engine.shutdown_jobs());
}

#[test]
fn save_as_refreshes_recovery_path_after_a_concurrent_edit() {
    let dir = TestDir::new();
    let mut project = source();
    project.duration_ms = 180_000;
    project.waveform = (0..180_000)
        .map(|start_ms| WaveformPeak {
            start_ms,
            end_ms: start_ms + 1,
            min: -0.25,
            max: 0.25,
            rms: 0.1,
        })
        .collect();
    let engine = Engine::new(project);
    engine.enable_recovery(dir.path("recovery")).unwrap();
    let old = dir.path("old.json");
    let new = dir.path("new.json");
    engine
        .execute_json(json!({"command":"save_project","path":old}))
        .unwrap();
    let saving = engine.clone();
    let new_for_save = new.clone();
    let save = thread::spawn(move || {
        saving
            .execute_json(json!({"command":"save_project","path":new_for_save}))
            .unwrap()
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while !fs::read_dir(&dir.0).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".new.json.")
    }) {
        assert!(
            Instant::now() < deadline,
            "Save as did not start its atomic write"
        );
        thread::sleep(Duration::from_millis(1));
    }
    engine
        .execute_json(
            json!({"command":"add_marker","start_ms":1000,"end_ms":2000,"label":"during save"}),
        )
        .unwrap();
    engine.flush_recovery().unwrap();
    save.join().unwrap();
    assert!(engine.status().dirty);
    engine.flush_recovery().unwrap();
    let stored: Value = serde_json::from_slice(&fs::read(&snapshots(&dir)[0]).unwrap()).unwrap();
    assert_eq!(stored["project_path"], new.to_string_lossy().as_ref());
    assert_eq!(stored["project"]["markers"].as_array().unwrap().len(), 1);
    assert!(Project::load(old).unwrap().markers.is_empty());
    assert!(Project::load(new).unwrap().markers.is_empty());
}

#[test]
fn crash_restart_keeps_project_path_and_never_writes_the_saved_file() {
    let dir = TestDir::new();
    let saved = dir.path("show.cliptit.json");
    source().save(&saved).unwrap();
    let original = fs::read(&saved).unwrap();
    let crashed = Engine::new(Project::default());
    crashed.enable_recovery(dir.path("recovery")).unwrap();
    crashed
        .execute_json(json!({"command":"load_project","path":saved}))
        .unwrap();
    crashed
        .execute_json(
            json!({"command":"add_marker","start_ms":4321,"end_ms":5432,"label":"Unsaved"}),
        )
        .unwrap();
    crashed.flush_recovery().unwrap();
    drop(crashed);

    let restarted = Engine::new(Project::default());
    restarted.enable_recovery(dir.path("recovery")).unwrap();
    // The background writer can briefly hold the last engine reference after
    // drop. A simulated crash is complete only after it releases the OS lock.
    let deadline = Instant::now() + Duration::from_secs(5);
    while restarted
        .recovery_entries()
        .unwrap()
        .iter()
        .any(|entry| entry.owner_active)
    {
        assert!(
            Instant::now() < deadline,
            "crashed session still owns its lock"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let listed = restarted
        .execute_json(json!({"command":"list_recovery"}))
        .unwrap();
    let entry = &listed["entries"][0];
    assert_eq!(entry["project_path"], saved.to_string_lossy().as_ref());
    restarted
        .execute_json(json!({"command":"recover_project","session_id":entry["session_id"]}))
        .unwrap();
    let state = restarted.snapshot();
    assert!(state.dirty);
    assert_eq!(state.project_path.as_deref(), saved.to_str());
    assert_eq!(
        (
            state.project.markers[0].start_ms,
            state.project.markers[0].end_ms
        ),
        (4_321, 5_432)
    );
    assert_eq!(fs::read(&saved).unwrap(), original);

    // The user saves explicitly. Recovery data then goes away.
    restarted
        .execute_json(json!({"command":"save_project"}))
        .unwrap();
    assert_eq!(Project::load(&saved).unwrap().markers.len(), 1);
    restarted.flush_recovery().unwrap();
    assert!(snapshots(&dir).is_empty());
}

#[test]
fn unreadable_snapshots_are_listed_and_can_be_discarded() {
    let dir = TestDir::new();
    let engine = recovering_engine(&dir);
    let session = "0123456789abcdef0123456789abcdef";
    fs::write(
        dir.path("recovery")
            .join(format!("{session}.recovery.json")),
        b"{\"format_version\":99",
    )
    .unwrap();
    let entries = engine.recovery_entries().unwrap();
    assert_eq!(entries.len(), 1);
    assert!(entries[0].error.is_some());
    assert!(
        engine
            .execute_json(json!({"command":"recover_project","session_id":session}))
            .is_err()
    );
    assert!(!engine.status().dirty);
    let own = engine.recovery_status().session_id.unwrap();
    assert_eq!(
        engine
            .execute_json(json!({"command":"discard_recovery","session_id":own}))
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    assert_eq!(
        engine
            .execute_json(json!({"command":"discard_recovery","session_id":"../settings"}))
            .unwrap_err()
            .code,
        ErrorCode::Validation
    );
    engine
        .execute_json(json!({"command":"discard_recovery","session_id":session}))
        .unwrap();
    assert!(engine.recovery_entries().unwrap().is_empty());
}

#[test]
fn recovery_write_errors_are_reported_and_cleared_after_a_later_write() {
    let dir = TestDir::new();
    let engine = recovering_engine(&dir);
    let recovery = dir.path("recovery");
    let lock = fs::read_dir(&recovery).unwrap().next().unwrap().unwrap();
    let lock_name = lock.file_name();
    let lock_bytes = fs::read(lock.path()).unwrap();
    fs::remove_dir_all(&recovery).unwrap();
    fs::write(&recovery, b"not a directory").unwrap();
    engine
        .execute_json(json!({"command":"add_marker","start_ms":1000,"end_ms":2000,"label":"Keep"}))
        .unwrap();
    let error = engine.flush_recovery().unwrap_err();
    assert!(
        error
            .message
            .starts_with("Recovery snapshot was not updated")
    );
    let status = engine.status();
    assert!(status.dirty);
    assert_eq!(status.recovery.written_revision, None);
    assert!(status.recovery.error.is_some());

    fs::remove_file(&recovery).unwrap();
    fs::create_dir_all(&recovery).unwrap();
    fs::write(recovery.join(lock_name), lock_bytes).unwrap();
    let status = engine.flush_recovery().unwrap();
    assert!(status.error.is_none());
    assert_eq!(
        status.written_revision,
        Some(engine.status().project_revision)
    );
}

#[test]
fn explicit_discard_removes_the_snapshot_until_the_next_change() {
    let dir = TestDir::new();
    let engine = recovering_engine(&dir);
    engine
        .execute_json(json!({"command":"add_marker","start_ms":1000,"end_ms":2000,"label":"Gone"}))
        .unwrap();
    engine.flush_recovery().unwrap();
    assert_eq!(snapshots(&dir).len(), 1);
    engine.discard_session_recovery().unwrap();
    assert!(snapshots(&dir).is_empty());
    engine.flush_recovery().unwrap();
    assert!(snapshots(&dir).is_empty());
    engine
        .execute_json(json!({"command":"add_marker","start_ms":3000,"end_ms":4000,"label":"New"}))
        .unwrap();
    engine.flush_recovery().unwrap();
    assert_eq!(snapshots(&dir).len(), 1);
}

#[test]
fn cancelled_jobs_leave_the_project_clean_and_running_jobs_need_a_policy() {
    let dir = TestDir::new();
    let engine = helper_engine(&dir, "import time\ntime.sleep(30)\n");
    let mut request = JobRequest::new(HelperOperation::Waveform);
    request.input_path = Some("source.mp4".into());
    let id = engine.execute(Command::StartJob { request }).unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_owned();
    // A clean project with a running job still needs an explicit replacement policy.
    unsaved_conflict(engine.execute_json(json!({"command":"new_project"})));
    let error = engine
        .execute_json(json!({"command":"load_demo"}))
        .unwrap_err();
    assert_eq!(error.details.unwrap()["active_jobs"], 1);
    engine
        .execute_json(json!({"command":"cancel_job","id":id}))
        .unwrap();
    assert_eq!(wait_job(&engine, &id).status, JobStatus::Cancelled);
    let status = engine.status();
    assert!(!status.dirty);
    assert!(engine.snapshot().project.waveform.is_empty());
    engine.flush_recovery().unwrap();
    assert!(snapshots(&dir).is_empty());
    engine.execute_json(json!({"command":"load_demo"})).unwrap();

    // With an explicit policy, replacement cancels the running job.
    let mut request = JobRequest::new(HelperOperation::Waveform);
    request.input_path = Some("source.mp4".into());
    let id = engine.execute(Command::StartJob { request }).unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_owned();
    engine
        .execute_json(json!({"command":"new_project","discard_unsaved":true}))
        .unwrap();
    assert_eq!(wait_job(&engine, &id).status, JobStatus::Cancelled);
}

#[test]
fn media_job_does_not_replace_edits_made_after_it_started() {
    let dir = TestDir::new();
    let media = dir.path("media.mp4");
    fs::write(&media, b"media").unwrap();
    let script = format!(
        r#"import argparse,json,pathlib,time
p=argparse.ArgumentParser();p.add_argument('operation');p.add_argument('--request');p.add_argument('--output');a=p.parse_args()
r=json.loads(pathlib.Path(a.request).read_text());time.sleep(.4)
pathlib.Path(a.output).write_text(json.dumps({{'format_version':1,'kind':'media','source_id':r['source_id'],'data':{{'media_path':{},'duration_ms':5000}}}}))
"#,
        serde_json::to_string(&media.to_string_lossy()).unwrap()
    );
    let engine = helper_engine(&dir, &script);
    let mut request = JobRequest::new(HelperOperation::ProbeMedia);
    request.input_path = Some(media.to_string_lossy().into_owned());
    let id = engine.execute(Command::StartJob { request }).unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_owned();
    engine
        .execute_json(
            json!({"command":"add_marker","start_ms":1000,"end_ms":2000,"label":"During"}),
        )
        .unwrap();
    let job = wait_job(&engine, &id);
    assert_eq!(job.status, JobStatus::Stale, "{job:?}");
    let snapshot = engine.snapshot();
    assert_eq!(snapshot.project.id, "source-a");
    assert_eq!(snapshot.project.markers.len(), 1);
    assert!(snapshot.dirty);

    // Confirmed at start and unchanged since: the media result replaces the project.
    let mut request = JobRequest::new(HelperOperation::ProbeMedia);
    request.input_path = Some(media.to_string_lossy().into_owned());
    request.discard_unsaved = true;
    let id = engine.execute(Command::StartJob { request }).unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(wait_job(&engine, &id).status, JobStatus::Succeeded);
    assert_eq!(engine.snapshot().project.duration_ms, 5_000);
}
