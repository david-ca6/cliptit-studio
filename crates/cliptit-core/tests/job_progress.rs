use cliptit_core::*;
use serde_json::json;
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct Rig {
    engine: Engine,
    directory: PathBuf,
}

impl Rig {
    fn new(script: &str) -> Self {
        let directory = std::env::temp_dir().join(format!(
            "cliptit-progress-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&directory).unwrap();
        let script_path = directory.join("helper.py");
        fs::write(&script_path, format!(r#"import argparse,json,os,pathlib,sys,time
p=argparse.ArgumentParser();p.add_argument('operation');p.add_argument('--request');p.add_argument('--output');a=p.parse_args()
r=json.loads(pathlib.Path(a.request).read_text());directory=pathlib.Path(a.output).parent
def emit(**fields):
    print(json.dumps(dict(format_version=1,helper='ClipTit helper',event='progress',**fields)),file=sys.stderr,flush=True)
def gate(name):
    while not (directory/name).exists(): time.sleep(0.01)
{script}
"#)).unwrap();
        let engine = Engine::new(Project {
            id: "test-source".into(),
            duration_ms: 10_000,
            chat: vec![ChatMessage {
                id: "keep".into(),
                author: "viewer".into(),
                author_id: None,
                author_name: None,
                text: "existing".into(),
                time_ms: 1_000,
            }],
            ..Project::default()
        })
        .with_helper_config(HelperConfig {
            script_path,
            work_dir: directory.join("jobs"),
            ..HelperConfig::default()
        });
        Self { engine, directory }
    }

    fn start(&self, mode: &str) -> String {
        let mut request = JobRequest::new(HelperOperation::DownloadChat);
        request.url = Some("https://www.twitch.tv/videos/123".into());
        request.language = Some(mode.into());
        self.engine.execute(Command::StartJob { request }).unwrap()["job_id"]
            .as_str()
            .unwrap()
            .into()
    }

    fn release(&self, id: &str, name: &str) {
        fs::write(self.directory.join("jobs").join(id).join(name), b"").unwrap();
    }

    fn wait(&self, id: &str, predicate: impl Fn(&Job) -> bool) -> Job {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let job = self
                .engine
                .status()
                .jobs
                .into_iter()
                .find(|j| j.id == id)
                .unwrap();
            if predicate(&job) {
                return job;
            }
            assert!(
                Instant::now() < deadline,
                "job did not reach expected state: {job:?}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.engine.shutdown_jobs();
        let _ = fs::remove_dir_all(&self.directory);
    }
}

#[test]
fn live_progress_survives_pipe_floods_and_coalesces_revisions() {
    let rig = Rig::new(
        r#"
os.write(2,b'native library loading\n')
emit(phase='load_model')
gate('decode')
for i in range(1,5001):
    os.write(1,b'unused stdout'*32)
    emit(phase='transcribe',processed_ms=i,chunks_processed=i)
gate('finish')
os.write(2,b'terminal diagnostic\n')
pathlib.Path(a.output).write_text(json.dumps(dict(format_version=1,kind='chat',source_id=r['source_id'],data=dict(chat=[]))))
"#,
    );
    let id = rig.start("stream");
    let loading = rig.wait(&id, |j| {
        j.progress
            .as_ref()
            .is_some_and(|p| p.phase == JobPhase::LoadModel)
    });
    assert_eq!(loading.status, JobStatus::Running);
    let progress = loading.progress.unwrap();
    assert_eq!((progress.processed_ms, progress.duration_ms), (None, None));
    assert!(loading.diagnostics.contains("native library loading"));
    let before = rig.engine.status();
    let started = Instant::now();
    rig.release(&id, "decode");
    let measured = rig.wait(&id, |j| {
        j.progress
            .as_ref()
            .is_some_and(|p| p.chunks_processed == Some(5000))
    });
    assert_eq!(measured.status, JobStatus::Running);
    assert!(measured.diagnostics.len() <= 32 * 1024);
    let after = rig.engine.status();
    assert!(after.revision - before.revision <= (started.elapsed().as_millis() / 250) as u64 + 2);
    assert_eq!(before.project_revision, after.project_revision);
    let status = rig.engine.execute(Command::GetStatus).unwrap();
    assert_eq!(status["jobs"][0]["progress"]["phase"], "transcribe");
    assert_eq!(status["jobs"][0]["progress"]["processed_ms"], 5000);
    rig.release(&id, "finish");
    let terminal = rig.wait(&id, |j| j.status == JobStatus::Succeeded);
    assert!(terminal.diagnostics.ends_with("terminal diagnostic\n"));
    assert!(terminal.diagnostics.len() <= 32 * 1024);
    assert_eq!(
        rig.engine.status().project_revision,
        before.project_revision
    );
}

#[test]
fn empty_and_unavailable_replay_results_explain_why_existing_chat_is_kept() {
    let rig = Rig::new(
        r#"
mode=r['language']
data=dict(chat=[],message_count=0,availability='empty_or_unavailable')
if mode=='outside': data.update(availability='outside_source',skipped_outside_source=12,duplicate_messages=2,limited=True)
if mode=='untimed': data.update(availability='no_source_time',skipped_without_source_time=7)
out=dict(format_version=1,kind='chat',source_id=r['source_id'],data=data)
if mode=='unavailable':
    out.pop('data');out['error']=dict(code='chat_unavailable',message='Replay is disabled',details='provider details')
pathlib.Path(a.output).write_text(json.dumps(out))
if mode=='unavailable': sys.exit(1)
"#,
    );
    let before = rig.engine.snapshot();
    for (mode, message) in [
        ("empty", "empty or unavailable"),
        ("outside", "inside the source duration"),
        ("untimed", "usable source timestamps"),
    ] {
        let id = rig.start(mode);
        let job = rig.wait(&id, |j| j.status == JobStatus::Succeeded);
        let result = job.chat_result.unwrap();
        assert!(result.existing_chat_preserved);
        assert!(result.summary().contains(message));
        assert!(result.summary().contains("Existing chat was kept"));
        if mode == "outside" {
            assert_eq!(result.skipped_outside_source, 12);
            assert_eq!(result.duplicate_messages, 2);
            assert!(result.limited);
        }
        assert_eq!(rig.engine.snapshot().project, before.project);
        assert_eq!(
            rig.engine.status().project_revision,
            before.project_revision
        );
    }
    let id = rig.start("unavailable");
    let job = rig.wait(&id, |j| j.status == JobStatus::Failed);
    let error = job.error.unwrap();
    assert!(
        error
            .message
            .contains("chat_unavailable: Replay is disabled")
    );
    assert_eq!(error.details.unwrap()["details"], "provider details");
    assert_eq!(rig.engine.snapshot().project, before.project);
}

#[test]
fn nonempty_replay_replaces_chat_and_retains_terminal_counts() {
    let rig = Rig::new(
        r#"
data=dict(chat=[dict(id='new',author='viewer',text='new',time_ms=2000)],message_count=1,
          availability='available',skipped_outside_source=2,skipped_without_source_time=3,duplicate_messages=4,limited=True,
          provider='youtube',provider_messages=10,ignored_provider_actions=5,stop_reason='limit',limit_reached=True,
          adapter=dict(name='yt-dlp',version='test'))
pathlib.Path(a.output).write_text(json.dumps(dict(format_version=1,kind='chat',source_id=r['source_id'],data=data)))
"#,
    );
    let id = rig.start("available");
    let job = rig.wait(&id, |j| j.status == JobStatus::Succeeded);
    assert_eq!(rig.engine.snapshot().project.chat[0].id, "new");
    let result = job.chat_result.unwrap();
    assert_eq!(result.message_count, 1);
    assert!(!result.existing_chat_preserved);
    assert!(result.summary().contains("Imported 1"));
    let serialized = serde_json::to_value(result).unwrap();
    assert_eq!(serialized["skipped_without_source_time"], 3);
    assert_eq!(serialized["duplicate_messages"], 4);
    assert_eq!(serialized["provider"], "youtube");
    assert_eq!(serialized["provider_messages"], 10);
    assert_eq!(serialized["ignored_provider_actions"], 5);
    assert_eq!(serialized["stop_reason"], "limit");
    assert_eq!(serialized["limit_reached"], true);
    assert_eq!(serialized["adapter"]["name"], "yt-dlp");
}

#[test]
fn cancelling_a_live_job_keeps_diagnostics_and_fences_its_result() {
    let rig = Rig::new(
        r#"
emit(phase='chat',messages=1000)
gate('finish')
pathlib.Path(a.output).write_text(json.dumps(dict(format_version=1,kind='chat',source_id=r['source_id'],data=dict(chat=[]))))
"#,
    );
    let id = rig.start("cancel");
    rig.wait(&id, |j| {
        j.progress
            .as_ref()
            .is_some_and(|p| p.messages == Some(1000))
    });
    let before = rig.engine.snapshot().project;
    rig.engine
        .execute(Command::CancelJob { id: id.clone() })
        .unwrap();
    let job = rig.wait(&id, |j| j.status == JobStatus::Cancelled);
    assert!(job.diagnostics.contains("1000"));
    assert!(job.chat_result.is_none());
    assert_eq!(rig.engine.snapshot().project, before);
}

#[test]
fn source_replacement_fences_live_updates_even_when_the_source_id_is_reused() {
    let rig = Rig::new(
        r#"
emit(phase='chat',messages=1000)
gate('finish')
emit(phase='chat',messages=9999)
"#,
    );
    let id = rig.start("replace");
    let running = rig.wait(&id, |j| {
        j.progress
            .as_ref()
            .is_some_and(|p| p.messages == Some(1000))
    });
    let replacement = rig.engine.snapshot().project;
    rig.engine
        .execute(Command::ImportProject {
            project: Box::new(replacement.clone()),
            discard_unsaved: true,
        })
        .unwrap();
    rig.release(&id, "finish");
    let terminal = rig.wait(&id, |j| j.status == JobStatus::Cancelled);
    assert_eq!(terminal.progress, running.progress);
    assert_eq!(rig.engine.snapshot().project, replacement);
}

#[test]
fn empty_import_artifacts_cannot_silently_clear_existing_chat() {
    let rig = Rig::new("");
    let artifact = rig.directory.join("empty.json");
    fs::write(&artifact, json!({"format_version":1,"kind":"chat","source_id":"test-source","data":{"chat":[],"availability":"empty_or_unavailable"}}).to_string()).unwrap();
    let result = rig
        .engine
        .execute(Command::ImportArtifact {
            path: artifact.to_string_lossy().into_owned(),
            discard_unsaved: false,
        })
        .unwrap();
    assert_eq!(result["chat_result"]["existing_chat_preserved"], true);
    assert_eq!(rig.engine.snapshot().project.chat[0].id, "keep");
}
