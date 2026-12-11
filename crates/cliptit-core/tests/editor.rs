use cliptit_core::{Engine, ErrorCode, Project};
use serde_json::{Value, json};

const CLIP: &str = "demo-marker-duck";

fn open(engine: &Engine) -> String {
    engine
        .execute_json(json!({"command":"open_editor","marker_id":CLIP}))
        .unwrap();
    engine.snapshot().sequence.unwrap().segments[0].id.clone()
}
fn action(engine: &Engine, op: Value) {
    engine
        .execute_json(json!({"command":"editor","action":op}))
        .unwrap();
}

#[test]
fn opening_seeking_and_closing_preserve_source_state_and_project() {
    let engine = Engine::demo();
    engine
        .execute_json(json!({"command":"seek","position_ms":43567}))
        .unwrap();
    let before = engine.snapshot();
    assert!(
        engine
            .execute_json(json!({"command":"open_editor","marker_id":"demo-marker-laugh"}))
            .is_err()
    );
    open(&engine);
    assert!(engine.execute_json(json!({"command":"play"})).is_err());
    action(&engine, json!({"op":"seek","position_ms":25599}));
    action(&engine, json!({"op":"play"}));
    std::thread::sleep(std::time::Duration::from_millis(5));
    let end = engine.status().editor.unwrap();
    assert_eq!(end.position_ms, 25600);
    assert!(!end.playing);
    action(&engine, json!({"op":"close"}));
    let after = engine.snapshot();
    assert_eq!(before.project, after.project);
    assert_eq!(before.project_revision, after.project_revision);
    assert_eq!(before.transport.position_ms, after.transport.position_ms);
    assert_eq!(before.dirty, after.dirty);
    assert!(after.editor.is_none() && after.sequence.is_none());
}

#[test]
fn sequence_history_reload_and_stale_edit_fences() {
    let engine = Engine::demo();
    let mut snapshot = engine.snapshot();
    let id = open(&engine);
    engine.refresh_snapshot(&mut snapshot);
    let version = snapshot.editor.as_ref().unwrap().version;
    let split = json!({"command":"editor","expected_version":version,"action":{"op":"apply","action":{"op":"split","id":id,"at_ms":3500}}});
    engine.execute_json(split.clone()).unwrap();
    assert_eq!(
        engine.execute_json(split.clone()).unwrap_err().code,
        ErrorCode::Conflict
    );
    engine.refresh_snapshot(&mut snapshot);
    assert!(snapshot.dirty);
    assert_eq!(snapshot.project.sequences[CLIP].segments.len(), 2);
    assert_eq!(
        snapshot.project.sequences[CLIP],
        *snapshot.sequence.as_ref().unwrap()
    );
    action(&engine, json!({"op":"undo"}));
    assert!(engine.snapshot().project.sequences.is_empty());
    action(&engine, json!({"op":"redo"}));
    let path = std::env::temp_dir().join(format!("cliptit-{}.cliptit.json", id));
    engine
        .execute_json(json!({"command":"save_project","path":path}))
        .unwrap();
    assert_eq!(Project::load(&path).unwrap(), snapshot.project);
    engine
        .execute_json(json!({"command":"load_project","path":path}))
        .unwrap();
    std::fs::remove_file(&path).unwrap();
    assert!(engine.status().editor.is_none());
    assert_eq!(open(&engine), id);
    assert!(engine.execute_json(split).is_err());
    assert!(!engine.status().editor.unwrap().can_undo);
    assert_eq!(engine.snapshot().sequence, snapshot.sequence);
    assert_eq!(
        engine.snapshot().project.transcript,
        snapshot.project.transcript
    );
}

#[test]
fn edited_moment_requires_explicit_current_deletion_and_valid_parent() {
    let engine = Engine::demo();
    open(&engine);
    action(
        &engine,
        json!({"op":"apply","action":{"op":"set_track","track":2,"volume":0.3}}),
    );
    action(&engine, json!({"op":"close"}));
    let mut project = engine.snapshot().project;
    let seq = project.sequences.remove(CLIP).unwrap();
    project
        .sequences
        .insert("demo-marker-laugh".into(), seq.clone());
    assert!(project.validate().is_err());
    project.sequences.clear();
    project.sequences.insert("not-present".into(), seq);
    assert!(project.validate().is_err());
    assert!(
        engine
            .execute_json(json!({"command":"delete_marker","id":CLIP}))
            .is_err()
    );
    assert!(
        engine
            .execute_json(json!({"command":"update_marker","id":CLIP,"end_ms":337400}))
            .is_err()
    );
    let delete = json!({"command":"delete_edited_clip","id":CLIP,"expected_project_revision":engine.status().project_revision});
    engine
        .execute_json(json!({"command":"update_marker","id":CLIP,"label":"Renamed"}))
        .unwrap();
    assert!(engine.execute_json(delete).is_err());
    engine.execute_json(json!({"command":"delete_edited_clip","id":CLIP,"expected_project_revision":engine.status().project_revision})).unwrap();
    let project = engine.snapshot().project;
    assert!(project.sequences.is_empty());
    assert!(!project.markers.iter().any(|m| m.id == CLIP));
    project.validate().unwrap();
}
