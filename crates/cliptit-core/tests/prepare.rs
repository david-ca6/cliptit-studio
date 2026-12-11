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
pathlib.Path(args['--output']).write_text(json.dumps({'format_version':1,'kind':'transcript','source_id':args['--source-id'],
  'data':{'spans':[{'id':'s0','start_ms':0,'end_ms':900,'text':'hello chat','words':[{'text':'hello','start_ms':0,'end_ms':400},{'text':'chat','start_ms':500,'end_ms':900}]}],
  'provenance':{'model_id':'cohere-transcribe-2.0-nano','runtime':'fake-native','timestamp_granularity':'word'}}}))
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
