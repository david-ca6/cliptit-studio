//! One-link preparation through the shared command layer, with fake helpers.
//! No network, no model weights, no real inference.

use cliptit_core::*;
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);
const URL: &str = "https://www.twitch.tv/videos/2955073909";

const HELPER: &str = r#"import argparse,json,os,pathlib,sys,time
root=pathlib.Path(__file__).parent
if sys.argv[1]=='doctor':
    (root/'doctor-started').touch()
    while (root/'gate-doctor').exists(): time.sleep(0.01)
    missing=[] if not (root/'no-yamnet').exists() else ['tensorflow']
    ready=lambda m:{'ready':not m,'missing':m}
    print(json.dumps({'format_version':1,'python':{'executable':sys.executable,'version':'3.12.0'},'programs':{},'packages':{},
      'features':{'local_media':ready([]),'waveform':ready([]),'vod_download':ready([]),'replay_chat':ready([]),
      'native_transcription':ready([]),'yamnet':ready(missing)}}))
    sys.exit(0)
p=argparse.ArgumentParser();p.add_argument('operation');p.add_argument('--request');p.add_argument('--output');a=p.parse_args()
r=json.loads(pathlib.Path(a.request).read_text());out=pathlib.Path(a.output);d=out.parent
with open(root/'calls.log','a') as log: log.write(a.operation+'\n')
gate=root/('gate-'+a.operation)
while gate.exists(): time.sleep(0.01)
def done(kind,data=None,error=None):
    out.write_text(json.dumps({'format_version':1,'kind':kind,'source_id':r['source_id'],'data':data or {},'error':error}))
    sys.exit(1 if error else 0)
op=a.operation
if op=='download-vod':
    (d/'media').mkdir(); m=d/'media'/'source.mp4'; m.write_bytes(b'video')
    done('media',{'media_path':str(m),'duration_ms':10000,'title':'i lived','provider_url':r['url'],'synthetic':False})
if op=='download-chat':
    if (root/'fail-chat').exists(): done('chat',error={'code':'download_failed','message':'Replay chat request failed.'})
    done('chat',{'chat':[{'id':f'c{i}','author':f'user{i%3}','author_id':f'u{i%3}','text':'lol','time_ms':i*1000} for i in range(9)],'availability':'available'})
if op=='waveform':
    done('waveform',{'peaks':[{'start_ms':i*1000,'end_ms':(i+1)*1000,'min':-0.5,'max':0.5,'rms':0.2} for i in range(10)]})
if op=='classify':
    assert r.get('model_path','').endswith('yamnet'), r
    done('classifications',{'bands':[{'id':'b0','start_ms':0,'end_ms':960,'class_name':'Speech','class_id':0,'confidence':0.9}],
      'provenance':{'model_id':'google/yamnet/1','runtime':'fake','timestamp_granularity':'frame'}})
done('unknown',error={'code':'bad','message':op})
"#;

const ASR: &str = r#"#!/usr/bin/env python3
import json,pathlib,sys
args=dict(zip(sys.argv[1::2],sys.argv[2::2]))
root=pathlib.Path(__file__).parent
with open(root/'calls.log','a') as log: log.write('native-asr '+args['--family']+' '+args['--model']+'\n')
model_id={'parakeet':'parakeet-tdt-0.6b-v3','cohere-transcribe-2':'cohere-transcribe-2.0'}.get(args['--family'],'cohere-transcribe-2.0-nano')
pathlib.Path(args['--output']).write_text(json.dumps({'format_version':1,'kind':'transcript','source_id':args['--source-id'],
  'data':{'spans':[{'id':'s0','start_ms':0,'end_ms':900,'text':'hello chat','words':[{'text':'hello','start_ms':0,'end_ms':400},{'text':'chat','start_ms':500,'end_ms':900}]}],
  'provenance':{'model_id':model_id,'runtime':'fake-native','timestamp_granularity':'word'}}}))
"#;

struct Rig {
    engine: Engine,
    root: PathBuf,
    models: PathBuf,
}

fn sparse_gguf(path: &Path, architecture: &str, variant: &str, bytes: u64) {
    let mut data = b"GGUF".to_vec();
    data.extend(3_u32.to_le_bytes());
    data.extend(0_u64.to_le_bytes());
    data.extend(2_u64.to_le_bytes());
    for (key, value) in [
        ("general.architecture", architecture),
        ("stt.variant", variant),
    ] {
        data.extend((key.len() as u64).to_le_bytes());
        data.extend(key.as_bytes());
        data.extend(8_u32.to_le_bytes());
        data.extend((value.len() as u64).to_le_bytes());
        data.extend(value.as_bytes());
    }
    fs::write(path, &data).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_len(bytes)
        .unwrap();
}

fn yamnet(dir: &Path) {
    fs::create_dir_all(dir.join("variables")).unwrap();
    fs::create_dir_all(dir.join("assets")).unwrap();
    fs::write(dir.join("saved_model.pb"), b"graph").unwrap();
    fs::write(dir.join("variables/variables.index"), b"index").unwrap();
    let mut classes = String::from("index,mid,display_name\n");
    for index in 0..521 {
        classes.push_str(&format!("{index},/m/{index},Class {index}\n"));
    }
    fs::write(dir.join("assets/yamnet_class_map.csv"), classes).unwrap();
}

impl Rig {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "cliptit-prepare-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let root = fs::canonicalize(&root).unwrap();
        fs::write(root.join("helper.py"), HELPER).unwrap();
        let asr = root.join("fake-asr");
        fs::write(&asr, ASR).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&asr, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let models = root.join("models");
        fs::create_dir_all(&models).unwrap();
        let engine = Engine::new(Project::default())
            .with_helper_config(HelperConfig {
                script_path: root.join("helper.py"),
                native_asr_program: asr,
                work_dir: root.join("jobs"),
                ..HelperConfig::default()
            })
            .with_model_config(ModelConfig {
                app_dir: Some(root.join("app")),
                extra_roots: vec![models.clone()],
                skip_shared_roots: true,
            });
        Self {
            engine,
            root,
            models,
        }
    }

    fn install_models(&self) {
        sparse_gguf(
            &self.models.join("cohere-transcribe-2.0-nano-Q8_0.gguf"),
            "cohere_v2",
            "cohere-transcribe-2.0-nano",
            527_797_280,
        );
        yamnet(&self.models.join("yamnet"));
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.root.join("calls.log"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    fn prepare(&self, extra: Value) -> String {
        let mut command = json!({"command":"prepare_source","url":URL});
        command
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        self.engine.execute_json(command).unwrap()["preparation_id"]
            .as_str()
            .unwrap()
            .into()
    }

    /// Block until a marker file exists. The fake helper writes it.
    fn wait_for_file(&self, name: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.root.join(name).exists() {
            assert!(Instant::now() < deadline, "{name} did not appear");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Start a preparation whose preflight holds in the fake doctor until
    /// `release` runs.
    fn prepare_held(&self, extra: Value) -> String {
        fs::write(self.root.join("gate-doctor"), b"").unwrap();
        let _ = fs::remove_file(self.root.join("doctor-started"));
        let id = self.prepare(extra);
        self.wait_for_file("doctor-started");
        id
    }

    fn release(&self) {
        fs::remove_file(self.root.join("gate-doctor")).unwrap();
    }

    fn local_media(&self) -> PathBuf {
        let media = self.root.join("local.mp4");
        fs::write(&media, b"local video").unwrap();
        self.engine
            .execute_json(json!({"command":"import_media","path":media,"duration_ms":10000,"discard_unsaved":true}))
            .unwrap();
        media
    }

    fn job(&self, id: &str) -> Job {
        self.engine
            .status()
            .jobs
            .into_iter()
            .find(|job| job.id == id)
            .unwrap()
    }

    fn wait(&self, id: &str) -> Preparation {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let preparation = self
                .engine
                .status()
                .preparations
                .into_iter()
                .find(|preparation| preparation.id == id)
                .unwrap();
            if preparation.status.finished() {
                return preparation;
            }
            assert!(Instant::now() < deadline, "preparation did not finish");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.engine.shutdown_jobs();
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn stage(preparation: &Preparation, stage: PrepareStage) -> StageStatus {
    preparation.stage(stage).unwrap().status
}

#[test]
fn missing_models_stop_before_any_source_work_and_list_sizes_and_licenses() {
    let rig = Rig::new();
    let id = rig.prepare(json!({}));
    let preparation = rig.wait(&id);
    assert_eq!(preparation.status, PreparationStatus::NeedsSetup);
    let setup = preparation.setup.unwrap();
    let downloads = setup["model_downloads"].as_array().unwrap();
    let ids: Vec<_> = downloads
        .iter()
        .map(|model| model["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["cohere-transcribe-2.0-nano", "yamnet-1"]);
    assert_eq!(downloads[0]["bytes"], 527_797_280);
    assert_eq!(downloads[0]["license"], "Apache-2.0");
    assert_eq!(setup["consent"]["allow_model_download"], true);
    // No helper job ran and the project was not replaced.
    assert!(rig.calls().is_empty());
    assert!(rig.engine.status().jobs.is_empty());
    assert_eq!(rig.engine.snapshot().project.duration_ms, 0);
    // The plan command reports the same needs without starting anything.
    let plan = rig
        .engine
        .execute_json(json!({"command":"plan_preparation","url":URL}))
        .unwrap();
    assert_eq!(plan["ready"], false);
    assert!(rig.engine.status().jobs.is_empty());
}

#[test]
fn one_link_prepares_every_lane_then_reuses_completed_results() {
    let rig = Rig::new();
    rig.install_models();
    let id = rig.prepare(json!({}));
    let preparation = rig.wait(&id);
    assert_eq!(
        preparation.status,
        PreparationStatus::Succeeded,
        "{preparation:#?}"
    );
    for (name, expected) in [
        (PrepareStage::Media, StageStatus::Succeeded),
        (PrepareStage::Chat, StageStatus::Succeeded),
        (PrepareStage::Waveform, StageStatus::Succeeded),
        (PrepareStage::Transcript, StageStatus::Succeeded),
        (PrepareStage::AudioClasses, StageStatus::Succeeded),
        (PrepareStage::Graphs, StageStatus::Succeeded),
    ] {
        assert_eq!(stage(&preparation, name), expected, "{name:?}");
    }
    let project = rig.engine.snapshot().project;
    assert_eq!(project.title, "i lived");
    assert_eq!(project.chat.len(), 9);
    assert_eq!(project.waveform.len(), 10);
    assert_eq!(project.transcript[0].words.len(), 2);
    assert_eq!(project.classifications.len(), 1);
    assert!(!project.is_demo);
    let summary = preparation.summary.unwrap();
    assert_eq!(summary["unique_authors"], 3);
    assert_eq!(summary["transcript_words"], 2);
    // ASR ran through the native GGUF helper with the discovered Nano file.
    let calls = rig.calls();
    assert!(
        calls.iter().any(
            |call| call.starts_with("native-asr cohere-transcribe-2-nano ")
                && call.ends_with("cohere-transcribe-2.0-nano-Q8_0.gguf")
        ),
        "{calls:?}"
    );
    // The selection is persisted for later runs.
    let models = rig
        .engine
        .execute_json(json!({"command":"list_models"}))
        .unwrap();
    assert_eq!(
        models["selected"]["asr"]["model_id"],
        "cohere-transcribe-2.0-nano"
    );
    // A second preparation of the same link reuses every completed result.
    let jobs_before = rig.engine.status().jobs.len();
    let calls_before = rig.calls().len();
    let again = rig.prepare(json!({"discard_unsaved":true}));
    let again = rig.wait(&again);
    assert_eq!(again.status, PreparationStatus::Succeeded, "{again:#?}");
    for name in [
        PrepareStage::Media,
        PrepareStage::Chat,
        PrepareStage::Waveform,
        PrepareStage::Transcript,
        PrepareStage::AudioClasses,
    ] {
        assert_eq!(stage(&again, name), StageStatus::Reused, "{name:?}");
    }
    assert_eq!(rig.engine.status().jobs.len(), jobs_before);
    assert_eq!(rig.calls().len(), calls_before);
    let project = rig.engine.snapshot().project;
    assert_eq!(
        (
            project.chat.len(),
            project.transcript.len(),
            project.classifications.len()
        ),
        (9, 1, 1)
    );
}

#[test]
fn partial_failure_is_reported_and_retry_runs_only_the_failed_stage() {
    let rig = Rig::new();
    rig.install_models();
    fs::write(rig.root.join("fail-chat"), b"").unwrap();
    let id = rig.prepare(json!({"reuse_results":false}));
    let preparation = rig.wait(&id);
    assert_eq!(preparation.status, PreparationStatus::Partial);
    assert_eq!(stage(&preparation, PrepareStage::Chat), StageStatus::Failed);
    assert!(
        preparation
            .stage(PrepareStage::Chat)
            .unwrap()
            .message
            .contains("Replay chat request failed")
    );
    assert_eq!(
        stage(&preparation, PrepareStage::Graphs),
        StageStatus::Warning
    );
    assert_eq!(
        stage(&preparation, PrepareStage::Transcript),
        StageStatus::Succeeded
    );
    fs::remove_file(rig.root.join("fail-chat")).unwrap();
    let calls_before = rig.calls().len();
    let retried = rig
        .engine
        .execute_json(json!({"command":"retry_preparation","id":id}))
        .unwrap();
    assert_eq!(retried["resumed"], true);
    let preparation = rig.wait(&id);
    assert_eq!(
        preparation.status,
        PreparationStatus::Succeeded,
        "{preparation:#?}"
    );
    let new_calls = rig.calls()[calls_before..].to_vec();
    assert_eq!(new_calls, ["download-chat"]);
    assert_eq!(rig.engine.snapshot().project.chat.len(), 9);
}

#[test]
fn source_change_during_preparation_is_stale_and_never_touches_the_new_source() {
    let rig = Rig::new();
    rig.install_models();
    fs::write(rig.root.join("gate-waveform"), b"").unwrap();
    let id = rig.prepare(json!({}));
    // Wait until the waveform job is running on the prepared source.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !rig.calls().iter().any(|call| call == "waveform") {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    rig.engine
        .execute_json(json!({"command":"new_project","title":"other","discard_unsaved":true}))
        .unwrap();
    let other = rig.engine.snapshot().project.id;
    fs::remove_file(rig.root.join("gate-waveform")).unwrap();
    let preparation = rig.wait(&id);
    assert_eq!(
        preparation.status,
        PreparationStatus::Stale,
        "{preparation:#?}"
    );
    let project = rig.engine.snapshot().project;
    assert_eq!(project.id, other);
    assert!(project.waveform.is_empty() && project.chat.is_empty());
    // Retry refuses to resume on a different source.
    let error = rig
        .engine
        .execute_json(json!({"command":"retry_preparation","id":id}))
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Conflict);
}

#[test]
fn retry_with_another_model_replaces_the_completed_transcript() {
    let rig = Rig::new();
    rig.install_models();
    let id = rig.prepare(json!({"asr_model":"cohere-transcribe-2.0-nano"}));
    assert_eq!(rig.wait(&id).status, PreparationStatus::Succeeded);
    sparse_gguf(
        &rig.models.join("parakeet.gguf"),
        "parakeet",
        "tdt-0.6b-v3",
        739_508_576,
    );
    rig.engine
        .execute_json(
            json!({"command":"retry_preparation","id":id,"asr_model":"parakeet-tdt-0.6b-v3"}),
        )
        .unwrap();
    let preparation = rig.wait(&id);
    assert_eq!(
        preparation.status,
        PreparationStatus::Succeeded,
        "{preparation:#?}"
    );
    assert_eq!(
        stage(&preparation, PrepareStage::Transcript),
        StageStatus::Succeeded
    );
    assert_eq!(
        rig.engine
            .snapshot()
            .project
            .transcript_provenance
            .unwrap()
            .model_id,
        "parakeet-tdt-0.6b-v3"
    );
    assert_eq!(
        rig.calls()
            .iter()
            .filter(|call| call.starts_with("native-asr"))
            .count(),
        2
    );
}

#[test]
fn retry_uses_only_the_permissions_in_its_current_request() {
    let rig = Rig::new();
    rig.install_models();
    // Everything is ready, so these flags do not install or download anything.
    let id = rig.prepare(
        json!({"allow_partial":true,"allow_model_download":true,"install_dependencies":true}),
    );
    assert_eq!(rig.wait(&id).status, PreparationStatus::Succeeded);
    fs::write(rig.root.join("gate-doctor"), b"").unwrap();
    fs::remove_file(rig.root.join("doctor-started")).unwrap();
    rig.engine
        .execute_json(json!({"command":"retry_preparation","id":id}))
        .unwrap();
    rig.wait_for_file("doctor-started");
    let current = rig
        .engine
        .status()
        .preparations
        .into_iter()
        .find(|p| p.id == id)
        .unwrap();
    assert!(!current.options.allow_partial);
    assert!(!current.options.install_dependencies);
    assert!(!current.options.allow_model_download);
    assert!(current.approved_downloads.is_none());
    rig.release();
    assert_eq!(rig.wait(&id).status, PreparationStatus::Succeeded);
}

#[cfg(unix)]
#[test]
fn cancel_during_reuse_drains_jobs_started_by_earlier_stages() {
    use std::io::Write;
    let rig = Rig::new();
    rig.install_models();
    let first = rig.prepare(json!({}));
    assert_eq!(rig.wait(&first).status, PreparationStatus::Succeeded);
    let jobs = rig.engine.status().jobs;
    let waveform = jobs
        .iter()
        .find(|job| job.operation == HelperOperation::Waveform)
        .unwrap();
    fs::remove_file(waveform.artifact_path.as_ref().unwrap()).unwrap();
    fs::write(rig.root.join("gate-waveform"), b"").unwrap();
    let transcript = jobs
        .iter()
        .find(|job| job.operation == HelperOperation::Transcribe)
        .unwrap();
    let artifact = PathBuf::from(transcript.artifact_path.as_ref().unwrap());
    let request_path = artifact.parent().unwrap().join("request.json");
    let mut request: Value =
        serde_json::from_str(&fs::read_to_string(&request_path).unwrap()).unwrap();
    // Exclude this fixture from waveform reuse while retaining its transcript key.
    request["bucket_ms"] = json!(1);
    fs::write(&request_path, serde_json::to_vec(&request).unwrap()).unwrap();
    fs::remove_file(&artifact).unwrap();
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&artifact)
            .status()
            .unwrap()
            .success()
    );
    let (entered, reached) = std::sync::mpsc::channel();
    let (release, resume) = std::sync::mpsc::channel();
    let writer = thread::spawn(move || {
        let mut pipe = fs::File::options().write(true).open(artifact).unwrap();
        entered.send(()).unwrap();
        resume.recv_timeout(Duration::from_secs(10)).unwrap();
        let mut header = br#"{"kind":"transcript","data":{}}"#.to_vec();
        header.resize(1024, b' ');
        pipe.write_all(&header).unwrap();
    });
    let id = rig.prepare(json!({"discard_unsaved":true}));
    reached
        .recv_timeout(Duration::from_secs(10))
        .expect("reuse scan did not reach its gate");
    rig.engine
        .execute_json(json!({"command":"cancel_preparation","id":id}))
        .unwrap();
    release.send(()).unwrap();
    writer.join().unwrap();
    assert_eq!(rig.wait(&id).status, PreparationStatus::Cancelled);
    assert!(
        rig.engine
            .status()
            .jobs
            .iter()
            .all(|job| !matches!(job.status, JobStatus::Queued | JobStatus::Running))
    );
}

#[test]
fn missing_dependency_with_partial_consent_skips_only_that_stage() {
    let rig = Rig::new();
    rig.install_models();
    fs::write(rig.root.join("no-yamnet"), b"").unwrap();
    let id = rig.prepare(json!({}));
    let blocked = rig.wait(&id);
    assert_eq!(blocked.status, PreparationStatus::NeedsSetup);
    assert_eq!(
        blocked.setup.unwrap()["dependency_groups"],
        json!(["yamnet"])
    );
    rig.engine
        .execute_json(json!({"command":"retry_preparation","id":id,"allow_partial":true}))
        .unwrap();
    let preparation = rig.wait(&id);
    assert_eq!(preparation.status, PreparationStatus::Partial);
    assert_eq!(
        stage(&preparation, PrepareStage::AudioClasses),
        StageStatus::Skipped
    );
    assert_eq!(
        stage(&preparation, PrepareStage::Transcript),
        StageStatus::Succeeded
    );
    assert!(!rig.calls().iter().any(|call| call == "classify"));
    // A plain retry asks for setup again instead of inheriting partial consent.
    rig.engine
        .execute_json(json!({"command":"retry_preparation","id":id}))
        .unwrap();
    assert_eq!(rig.wait(&id).status, PreparationStatus::NeedsSetup);
}

#[test]
fn start_job_uses_local_models_by_family_and_refuses_missing_weights_early() {
    let rig = Rig::new();
    rig.install_models();
    let media = rig.root.join("local.mp4");
    fs::write(&media, b"video").unwrap();
    rig.engine
        .execute_json(json!({"command":"import_media","path":media,"duration_ms":10000}))
        .unwrap();
    // Parakeet is requested but only Cohere is installed: no fallback to Cohere.
    let error = rig
        .engine
        .execute_json(json!({"command":"start_job","request":{"operation":"transcribe","model":"parakeet-tdt-0.6b-v3"}}))
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::NotFound);
    assert_eq!(
        error.details.as_ref().unwrap()["reason"],
        "model_not_provisioned"
    );
    assert_eq!(
        error.details.unwrap()["downloads"][0]["id"],
        "parakeet-tdt-0.6b-v3"
    );
    assert!(rig.engine.status().jobs.is_empty());
    // The Cohere Nano request runs the native helper with the local GGUF.
    let job = rig
        .engine
        .execute_json(json!({"command":"start_job","request":{"operation":"transcribe","model":"cohere-transcribe-2.0-nano"}}))
        .unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_string();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = rig
            .engine
            .status()
            .jobs
            .into_iter()
            .find(|candidate| candidate.id == job)
            .unwrap()
            .status;
        if status == JobStatus::Succeeded {
            break;
        }
        assert!(
            matches!(status, JobStatus::Queued | JobStatus::Running),
            "{status:?}"
        );
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(rig.engine.snapshot().project.transcript.len(), 1);
}

/// A replacement or an edit after consent, made while the preflight still
/// runs, must refuse the old preparation. Nothing replaces the new project.
#[test]
fn consent_binds_to_the_project_at_start_even_during_a_held_preflight() {
    let rig = Rig::new();
    rig.install_models();
    // 1. A different source replaces the project.
    let id = rig.prepare_held(json!({"discard_unsaved":true,"allow_partial":true}));
    rig.engine
        .execute_json(
            json!({"command":"new_project","title":"Other source","discard_unsaved":true}),
        )
        .unwrap();
    let other = rig.engine.snapshot().project;
    rig.release();
    let preparation = rig.wait(&id);
    assert_eq!(
        preparation.status,
        PreparationStatus::Stale,
        "{preparation:#?}"
    );
    assert_eq!(rig.engine.snapshot().project, other);
    assert!(rig.calls().is_empty(), "{:?}", rig.calls());
    // 2. The same project id comes back as a new generation.
    let id = rig.prepare_held(json!({"discard_unsaved":true}));
    let mut same_id = other.clone();
    same_id.title = "Same id, reloaded".into();
    rig.engine
        .execute_json(json!({"command":"import_project","project":same_id,"discard_unsaved":true}))
        .unwrap();
    rig.release();
    let preparation = rig.wait(&id);
    assert_eq!(
        preparation.status,
        PreparationStatus::Stale,
        "{preparation:#?}"
    );
    assert_eq!(rig.engine.snapshot().project.title, "Same id, reloaded");
    assert!(rig.calls().is_empty());
    // 3. An edit after consent is not covered by it. The failure says why.
    rig.local_media();
    let id = rig.prepare_held(json!({"discard_unsaved":true}));
    rig.engine
        .execute_json(json!({"command":"add_marker","start_ms":10,"end_ms":20,"label":"keep me"}))
        .unwrap();
    let edited = rig.engine.snapshot().project;
    rig.release();
    let preparation = rig.wait(&id);
    assert_eq!(
        preparation.status,
        PreparationStatus::Failed,
        "{preparation:#?}"
    );
    assert!(
        preparation.message.contains("edited"),
        "{}",
        preparation.message
    );
    assert_eq!(rig.engine.snapshot().project, edited);
    assert!(rig.calls().is_empty());
    // A retry asks again and binds to the edited project.
    rig.engine
        .execute_json(json!({"command":"retry_preparation","id":id,"discard_unsaved":true}))
        .unwrap();
    let preparation = rig.wait(&id);
    assert_eq!(
        preparation.status,
        PreparationStatus::Succeeded,
        "{preparation:#?}"
    );
    assert_eq!(rig.engine.snapshot().project.title, "i lived");
}

/// Saving a later edit does not authorize replacing that active revision.
#[test]
fn saving_an_edit_during_download_does_not_extend_preparation_consent() {
    let rig = Rig::new();
    rig.install_models();
    rig.local_media();
    fs::write(rig.root.join("gate-download-vod"), b"").unwrap();
    let id = rig.prepare(json!({"discard_unsaved":true}));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !rig.calls().iter().any(|call| call == "download-vod") {
        assert!(Instant::now() < deadline, "download did not start");
        thread::sleep(Duration::from_millis(5));
    }
    rig.engine
        .execute_json(
            json!({"command":"add_marker","start_ms":10,"end_ms":20,"label":"saved after consent"}),
        )
        .unwrap();
    let path = rig.root.join("edited.cliptit.json");
    rig.engine
        .execute_json(json!({"command":"save_project","path":path}))
        .unwrap();
    assert!(!rig.engine.status().dirty);
    let edited = rig.engine.snapshot().project;
    fs::remove_file(rig.root.join("gate-download-vod")).unwrap();
    let preparation = rig.wait(&id);
    assert_eq!(
        preparation.status,
        PreparationStatus::Failed,
        "{preparation:#?}"
    );
    assert_eq!(rig.engine.snapshot().project, edited);
    assert_eq!(Project::load(path.to_str().unwrap()).unwrap(), edited);
}

/// A job that starts after consent is not covered. A job running at the
/// start is, and an ordinary preparation still replaces the project.
#[test]
fn only_jobs_running_at_consent_may_be_replaced() {
    let rig = Rig::new();
    rig.install_models();
    rig.local_media();
    fs::write(rig.root.join("gate-waveform"), b"").unwrap();
    let id = rig.prepare_held(json!({"discard_unsaved":true}));
    let later = rig
        .engine
        .execute_json(json!({"command":"start_job","request":{"operation":"waveform"}}))
        .unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_string();
    rig.release();
    let preparation = rig.wait(&id);
    assert_eq!(
        preparation.status,
        PreparationStatus::Failed,
        "{preparation:#?}"
    );
    assert!(
        preparation.message.contains("Another job"),
        "{}",
        preparation.message
    );
    assert!(matches!(
        rig.job(&later).status,
        JobStatus::Queued | JobStatus::Running
    ));
    assert_eq!(rig.engine.snapshot().project.title, "local");
    // The same job running when the user agrees is approved.
    let id = rig.prepare(json!({"discard_unsaved":true}));
    // The preparation's own waveform stage uses the same gate. Open it once
    // the new media replaced the project.
    let deadline = Instant::now() + Duration::from_secs(10);
    while rig.engine.snapshot().project.title != "i lived" {
        assert!(
            Instant::now() < deadline,
            "media did not replace the project"
        );
        thread::sleep(Duration::from_millis(5));
    }
    fs::remove_file(rig.root.join("gate-waveform")).unwrap();
    let preparation = rig.wait(&id);
    assert_eq!(
        preparation.status,
        PreparationStatus::Succeeded,
        "{preparation:#?}"
    );
    assert_eq!(rig.engine.snapshot().project.title, "i lived");
    assert_ne!(rig.job(&later).status, JobStatus::Succeeded);
}

/// A setup list belongs to one model. Changing the model plans again, and
/// consent given for another list never downloads or runs another family.
#[test]
fn consent_covers_only_the_listed_plan_for_the_selected_model() {
    let rig = Rig::new();
    yamnet(&rig.models.join("yamnet"));
    let id = rig.prepare(json!({"asr_model":"auto"}));
    let first = rig.wait(&id);
    assert_eq!(first.status, PreparationStatus::NeedsSetup);
    let downloads = |preparation: &Preparation| -> Vec<String> {
        preparation.setup.as_ref().unwrap()["model_downloads"]
            .as_array()
            .unwrap()
            .iter()
            .map(|model| model["id"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(downloads(&first), ["cohere-transcribe-2.0-nano"]);
    // Plan again for Parakeet: no consent, no source work.
    let planned = rig
        .engine
        .execute_json(json!({"command":"retry_preparation","id":id,"asr_model":"parakeet-tdt-0.6b-v3","plan_only":true}))
        .unwrap();
    assert_eq!(planned["plan_only"], true);
    let parakeet = rig.wait(&id);
    assert_eq!(parakeet.status, PreparationStatus::NeedsSetup);
    assert_eq!(
        parakeet.options.asr_model.as_deref(),
        Some("parakeet-tdt-0.6b-v3")
    );
    assert_eq!(downloads(&parakeet), ["parakeet-tdt-0.6b-v3"]);
    // Consent to the Parakeet list does not cover a switch back to Cohere:
    // nothing downloads, and the new list is shown instead.
    rig.engine
        .execute_json(json!({"command":"retry_preparation","id":id,"asr_model":"cohere-transcribe-2.0-nano","allow_model_download":true}))
        .unwrap();
    let switched = rig.wait(&id);
    assert_eq!(
        switched.status,
        PreparationStatus::NeedsSetup,
        "{switched:#?}"
    );
    assert_eq!(
        switched.approved_downloads,
        Some(vec!["parakeet-tdt-0.6b-v3".to_string()])
    );
    assert_eq!(downloads(&switched), ["cohere-transcribe-2.0-nano"]);
    assert!(switched.download.is_none());
    assert!(rig.calls().is_empty());
    // With both families local, the plan for Parakeet is ready and the run
    // uses the Parakeet family.
    rig.install_models();
    sparse_gguf(
        &rig.models.join("parakeet-tdt-0.6b-v3-Q8_0.gguf"),
        "parakeet",
        "tdt-0.6b-v3",
        739_508_576,
    );
    rig.engine
        .execute_json(json!({"command":"retry_preparation","id":id,"asr_model":"parakeet-tdt-0.6b-v3","plan_only":true}))
        .unwrap();
    let ready = rig.wait(&id);
    assert_eq!(ready.status, PreparationStatus::NeedsSetup);
    assert_eq!(ready.setup.as_ref().unwrap()["ready"], true);
    assert!(rig.calls().is_empty());
    rig.engine
        .execute_json(
            json!({"command":"retry_preparation","id":id,"asr_model":"parakeet-tdt-0.6b-v3"}),
        )
        .unwrap();
    let done = rig.wait(&id);
    assert_eq!(done.status, PreparationStatus::Succeeded, "{done:#?}");
    assert_eq!(done.models["asr"]["model_id"], "parakeet-tdt-0.6b-v3");
    let calls = rig.calls();
    assert!(
        calls
            .iter()
            .any(|call| call.starts_with("native-asr parakeet ")),
        "{calls:?}"
    );
    assert!(
        !calls.iter().any(|call| call.contains("cohere")),
        "{calls:?}"
    );
}

/// Earlier results are reused only when they are complete and match.
#[test]
fn reuse_refuses_limited_chat_and_reuses_vod_downloaded_over_another_source() {
    let rig = Rig::new();
    rig.install_models();
    // An intentionally limited chat download for the same link and clock.
    for (name, request, data) in [
        (
            "limited-request",
            json!({"url":URL,"duration_ms":10000,"limit":1}),
            json!({"chat":[{"id":"c0","author":"a","text":"hi","time_ms":0}],"availability":"available"}),
        ),
        (
            "limited-result",
            json!({"url":URL,"duration_ms":10000}),
            json!({"chat":[{"id":"c0","author":"a","text":"hi","time_ms":0}],"availability":"available",
                "limited":true,"limit_reached":true,"stop_reason":"limit"}),
        ),
    ] {
        let dir = rig.root.join("jobs").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("request.json"), request.to_string()).unwrap();
        fs::write(
            dir.join("artifact.json"),
            json!({"format_version":1,"kind":"chat","source_id":"old","data":data}).to_string(),
        )
        .unwrap();
    }
    // Another source with media is active when the link is prepared.
    rig.local_media();
    let id = rig.prepare(json!({"discard_unsaved":true}));
    let preparation = rig.wait(&id);
    assert_eq!(
        preparation.status,
        PreparationStatus::Succeeded,
        "{preparation:#?}"
    );
    assert_eq!(
        stage(&preparation, PrepareStage::Chat),
        StageStatus::Succeeded
    );
    assert_eq!(rig.engine.snapshot().project.chat.len(), 9);
    // The VOD request carries no media path from the source active then.
    let vod_job = preparation
        .stage(PrepareStage::Media)
        .unwrap()
        .job_id
        .clone()
        .unwrap();
    let request: Value = serde_json::from_str(
        &fs::read_to_string(rig.root.join("jobs").join(&vod_job).join("request.json")).unwrap(),
    )
    .unwrap();
    assert!(request.get("input_path").is_none(), "{request}");
    // Preparing the same link over another source again reuses that VOD.
    rig.local_media();
    let again = rig.prepare(json!({"discard_unsaved":true}));
    let again = rig.wait(&again);
    assert_eq!(again.status, PreparationStatus::Succeeded, "{again:#?}");
    assert_eq!(stage(&again, PrepareStage::Media), StageStatus::Reused);
    assert_eq!(stage(&again, PrepareStage::Chat), StageStatus::Reused);
    assert_eq!(
        rig.calls()
            .iter()
            .filter(|call| *call == "download-vod")
            .count(),
        1
    );
}

/// A model resolved through a Hugging Face snapshot link has an
/// extensionless blob path. It still runs in the native GGUF helper.
#[cfg(unix)]
#[test]
fn snapshot_blob_models_run_in_the_native_helper() {
    let rig = Rig::new();
    yamnet(&rig.models.join("yamnet"));
    let blobs = rig.models.join("hub/blobs");
    let snapshot = rig.models.join("hub/snapshots/rev");
    fs::create_dir_all(&blobs).unwrap();
    fs::create_dir_all(&snapshot).unwrap();
    sparse_gguf(
        &blobs.join("5f1e0c"),
        "cohere_v2",
        "cohere-transcribe-2.0-nano",
        527_797_280,
    );
    std::os::unix::fs::symlink(
        "../../blobs/5f1e0c",
        snapshot.join("cohere-transcribe-2.0-nano-Q8_0.gguf"),
    )
    .unwrap();
    let id = rig.prepare(json!({}));
    let preparation = rig.wait(&id);
    assert_eq!(
        preparation.status,
        PreparationStatus::Succeeded,
        "{preparation:#?}"
    );
    let calls = rig.calls();
    assert!(
        calls
            .iter()
            .any(|call| call.starts_with("native-asr cohere") && call.ends_with("5f1e0c")),
        "{calls:?}"
    );
    // A direct start_job resolves the same blob and also runs natively.
    let job = rig
        .engine
        .execute_json(json!({"command":"start_job","request":{"operation":"transcribe","model":"cohere-transcribe-2.0-nano"}}))
        .unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_string();
    let deadline = Instant::now() + Duration::from_secs(10);
    while rig.job(&job).status != JobStatus::Succeeded {
        assert!(
            matches!(rig.job(&job).status, JobStatus::Queued | JobStatus::Running),
            "{:?}",
            rig.job(&job)
        );
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        rig.calls()
            .iter()
            .filter(|call| call.starts_with("native-asr cohere"))
            .count(),
        2
    );
}
