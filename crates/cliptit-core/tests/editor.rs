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

#[test]
fn editor_steps_stop_at_overlay_edges_and_reverse_stops_at_zero() {
    let engine = Engine::demo();
    open(&engine);
    let source = engine.status().transport.position_ms;
    action(&engine, json!({"op":"step_frame","direction":1}));
    assert_eq!(engine.status().editor.unwrap().position_ms, 34);
    action(&engine, json!({"op":"step_frame","direction":-1}));
    assert_eq!(engine.status().editor.unwrap().position_ms, 0);
    action(
        &engine,
        json!({"op":"apply","action":{"op":"insert","track":2,"start_ms":90000,"end_ms":90010,"at_ms":10}}),
    );
    for (direction, target) in [(1, 10), (1, 20), (-1, 10), (-1, 0)] {
        action(&engine, json!({"op":"step_frame","direction":direction}));
        assert_eq!(engine.status().editor.unwrap().position_ms, target);
    }
    for invalid in [
        json!({"op":"step_frame","direction":0}),
        json!({"op":"set_rate","rate":0}),
        json!({"op":"set_rate","rate":-9}),
    ] {
        assert!(
            engine
                .execute_json(json!({"command":"editor","action":invalid}))
                .is_err()
        );
    }
    action(&engine, json!({"op":"seek","position_ms":10}));
    action(&engine, json!({"op":"set_rate","rate":-8.0}));
    action(&engine, json!({"op":"play"}));
    std::thread::sleep(std::time::Duration::from_millis(5));
    let e = engine.status().editor.unwrap();
    assert!(!e.playing);
    assert_eq!(e.position_ms, 0);
    assert_eq!(engine.status().transport.position_ms, source);
}

#[test]
fn saving_a_sequence_range_preserves_overlays_and_curves_and_bookmarks_use_the_picture() {
    let engine = Engine::demo();
    let id = open(&engine);
    for (offset, value) in [(0, 1.0), (4000, 3.0)] {
        action(
            &engine,
            json!({"op":"apply","action":{"op":"set_key","id":id,"parameter":"zoom","offset_ms":offset,"value":value}}),
        );
    }
    action(
        &engine,
        json!({"op":"apply","action":{"op":"insert","track":2,"start_ms":90000,"end_ms":92000,"at_ms":2000}}),
    );
    let original = engine.snapshot().sequence;
    action(
        &engine,
        json!({"op":"save_moment","start_ms":2050,"end_ms":2050,"label":"bookmark"}),
    );
    assert_eq!(
        engine.snapshot().project.markers.last().unwrap().start_ms,
        90050
    );
    action(
        &engine,
        json!({"op":"save_moment","start_ms":1000,"end_ms":3000,"label":"cut"}),
    );
    let snapshot = engine.snapshot();
    assert_eq!(snapshot.sequence, original);
    let marker = snapshot.project.markers.last().unwrap();
    let cut = &snapshot.project.sequences[&marker.id];
    assert_eq!(cut.duration_ms(), 2000);
    assert_eq!(cut.segments.len(), 2);
    let base = &cut.segments[0];
    assert_eq!((base.start_ms, base.end_ms), (338400, 340400));
    assert_eq!(base.zoom_keys[0].value, 1.5);
    assert_eq!(base.zoom_keys[1].value, 2.5);
    assert_eq!(cut.segments[1].at_ms, 1000);
    assert_eq!(cut.segments[1].end_ms, 91000);
    snapshot.project.validate().unwrap();
}

#[test]
fn native_preview_waits_for_the_current_play_request_only() {
    let engine = Engine::demo();
    open(&engine);
    action(&engine, json!({"op":"attach_preview"}));
    action(&engine, json!({"op":"play"}));
    let first = engine.status().editor.unwrap().waiting_for_preview.unwrap();
    action(&engine, json!({"op":"seek","position_ms":500}));
    action(&engine, json!({"op":"play"}));
    let second = engine.status().editor.unwrap().waiting_for_preview.unwrap();
    action(&engine, json!({"op":"preview_ready","play_id":first}));
    let e = engine.status().editor.unwrap();
    assert_eq!(e.waiting_for_preview, Some(second));
    assert_eq!(e.position_ms, 500);
    action(&engine, json!({"op":"preview_ready","play_id":second}));
    assert_eq!(engine.status().editor.unwrap().waiting_for_preview, None);
    action(&engine, json!({"op":"pause"}));
    action(&engine, json!({"op":"preview_ready","play_id":second}));
    assert!(!engine.status().editor.unwrap().playing);
}

#[test]
fn repeated_bounds_allow_rename_and_untouched_clip_can_be_deleted_after_close() {
    let engine = Engine::demo();
    open(&engine);
    let delete = json!({"command":"delete_marker","id":CLIP});
    assert!(
        engine
            .execute_json(delete.clone())
            .unwrap_err()
            .message
            .contains("retry delete_marker")
    );
    action(
        &engine,
        json!({"op":"apply","action":{"op":"set_track","track":0,"volume":0.7}}),
    );
    engine.execute_json(json!({"command":"update_marker","id":CLIP,"start_ms":337400,"end_ms":363000,"label":"new name"})).unwrap();
    assert!(
        engine
            .execute_json(json!({"command":"update_marker","id":CLIP,"end_ms":363001}))
            .is_err()
    );
    action(&engine, json!({"op":"undo"}));
    action(&engine, json!({"op":"close"}));
    engine.execute_json(delete).unwrap();
}

#[test]
fn late_source_positions_and_full_envelopes_can_be_split() {
    use cliptit_core::{EditAction, Keyframe, MAX_KEYFRAMES, MAX_TIMELINE_MS, Sequence};
    let start = MAX_TIMELINE_MS + 1;
    for offset in [0, 2000] {
        let mut seq = Sequence::new(start, start + 3000).unwrap();
        seq.segments[0].zoom_keys = (0..MAX_KEYFRAMES)
            .map(|i| Keyframe {
                offset_ms: i as u64 + offset,
                value: 2.0,
            })
            .collect();
        seq.apply(
            EditAction::Split {
                id: seq.segments[0].id.clone(),
                at_ms: 1500,
            },
            start + 3000,
        )
        .unwrap();
        assert_eq!(seq.segments.len(), 2);
        assert_eq!(
            seq.segments[0].zoom_keys.len() + seq.segments[1].zoom_keys.len(),
            MAX_KEYFRAMES + 1
        );
    }
}

#[test]
fn shorts_and_pan_survive_cuts_and_undo() {
    use cliptit_core::Parameter;
    let engine = Engine::demo();
    let id = open(&engine);
    action(
        &engine,
        json!({"op":"apply","action":{"op":"set_vertical","vertical":true}}),
    );
    for parameter in ["center_x", "center_y"] {
        for (ms, value) in [(0, 0.), (4000, 1.)] {
            action(
                &engine,
                json!({"op":"apply","action":{"op":"set_key","id":id,"parameter":parameter,"offset_ms":ms,"value":value}}),
            );
        }
    }
    let original = engine.snapshot().sequence.unwrap();
    assert!(original.vertical);
    action(
        &engine,
        json!({"op":"apply","action":{"op":"split","id":id,"at_ms":1000}}),
    );
    let split = engine.snapshot().sequence.unwrap();
    for p in [Parameter::CenterX, Parameter::CenterY] {
        assert_eq!(split.segments[0].value(p, 1000), 0.25);
        assert_eq!(split.segments[1].value(p, 0), 0.25);
        assert_eq!(split.segments[1].value(p, 1000), 0.5);
    }
    action(&engine, json!({"op":"undo"}));
    assert_eq!(engine.snapshot().sequence.unwrap(), original);
    action(
        &engine,
        json!({"op":"save_moment","start_ms":1000,"end_ms":3000,"label":"Short"}),
    );
    let project = engine.snapshot().project;
    let cut = &project.sequences[&project.markers.last().unwrap().id];
    assert!(cut.vertical);
    assert_eq!(cut.segments[0].value(Parameter::CenterX, 0), 0.25);
    assert_eq!(cut.segments[0].value(Parameter::CenterY, 2000), 0.75);
}

#[test]
fn legacy_sequences_default_to_source_ratio_and_centered_crop() {
    use cliptit_core::{Parameter, Sequence};
    let seq:Sequence=serde_json::from_value(json!({"levels":[1,1,1],"segments":[{"id":"a","at_ms":0,"track":0,"start_ms":0,"end_ms":1000,"zoom":2,"volume":1}]})).unwrap();
    assert!(!seq.vertical);
    for p in [Parameter::CenterX, Parameter::CenterY] {
        assert_eq!(seq.segments[0].value(p, 0), 0.5);
    }
    let mut bad = seq;
    bad.segments[0].center_x = 1.1;
    assert!(bad.validate(1000).is_err());
}
