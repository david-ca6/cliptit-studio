use cliptit_core::{Engine, ErrorCode, SubtitleStyle};
use serde_json::{Value, json};

const CLIP: &str = "demo-marker-duck";

fn open(engine: &Engine) {
    engine
        .execute_json(json!({"command":"open_editor","marker_id":CLIP}))
        .unwrap();
}

fn subtitle(action: Value) -> Value {
    json!({"command":"editor","action":{"op":"subtitles","action":action}})
}

fn generate() -> Value {
    subtitle(json!({"op":"generate","track":0,"max_words":7,"pause_ms":500}))
}

#[test]
fn generated_subtitles_use_sequence_time_and_share_editor_history() {
    let engine = Engine::demo();
    open(&engine);
    let original = engine.snapshot();
    let mut request = generate();
    request["expected_version"] = json!(original.editor.unwrap().version);
    engine.execute_json(request.clone()).unwrap();
    let generated = engine.snapshot();
    assert!(generated.dirty);
    assert_eq!(
        engine.execute_json(request).unwrap_err().code,
        ErrorCode::Conflict
    );
    assert_eq!(
        engine.snapshot().project_revision,
        generated.project_revision
    );

    let first = &generated.project.sequences[CLIP].subtitles.cues[0];
    assert_eq!(first.text, "I can make this");
    assert_eq!((first.start_ms, first.end_ms), (0, 1070));
    assert_eq!((first.words[1].start_ms, first.words[1].end_ms), (150, 320));
    engine
        .execute_json(json!({"command":"editor","action":{"op":"undo"}}))
        .unwrap();
    assert_eq!(engine.snapshot().project, original.project);
    engine
        .execute_json(json!({"command":"editor","action":{"op":"redo"}}))
        .unwrap();
    assert_eq!(engine.snapshot().sequence, generated.sequence);

    engine
        .execute_json(subtitle(json!({"op":"split","id":first.id,"after_word":2})))
        .unwrap();
    let split = engine.snapshot().sequence.unwrap().subtitles;
    assert_eq!(split.cues[0].text, "I can");
    assert_eq!(split.cues[1].text, "make this");
    engine
        .execute_json(subtitle(
            json!({"op":"merge","id":split.cues[0].id,"next":true}),
        ))
        .unwrap();
    let merged = engine.snapshot();
    let caption = &merged.sequence.unwrap().subtitles.cues[0];
    assert_eq!(caption.text, first.text);
    assert_eq!(caption.words, first.words);
    assert_eq!(merged.project.transcript, original.project.transcript);
}

#[test]
fn subtitle_styles_are_validated_atomically_and_survive_reload() {
    let engine = Engine::demo();
    open(&engine);
    let initial = engine.snapshot().sequence.unwrap();
    // A sequence without subtitles keeps the original file format.
    let legacy = serde_json::to_value(&initial).unwrap();
    assert!(legacy.get("subtitles").is_none());
    assert_eq!(
        serde_json::from_value::<cliptit_core::Sequence>(legacy).unwrap(),
        initial
    );

    engine.execute_json(generate()).unwrap();
    let style = SubtitleStyle {
        font: "Other computer font".into(),
        outer_px: 5,
        shadow_px: 11,
        ..SubtitleStyle::blue()
    };
    engine
        .execute_json(subtitle(json!({"op":"set_style","style":style})))
        .unwrap();
    let styled = engine.snapshot();
    assert_eq!(styled.project.sequences[CLIP].subtitles.style, style);
    for (prop, value) in [
        ("font", json!(" ")),
        ("font", json!("Bad\nFont")),
        ("font", json!("X".repeat(129))),
        ("fill", json!("#00FFXX")),
        ("outer_px", json!(25)),
        ("shadow_px", json!(31)),
    ] {
        let mut invalid = json!(style);
        invalid[prop] = value;
        let err = engine
            .execute_json(subtitle(json!({"op":"set_style","style":invalid})))
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation);
    }
    assert_eq!(engine.snapshot().sequence, styled.sequence);
    assert_eq!(
        engine.status().editor.unwrap().version,
        styled.editor.unwrap().version
    );

    let path = std::env::temp_dir().join(format!(
        "cliptit-subtitles-{}.cliptit.json",
        initial.segments[0].id
    ));
    engine
        .execute_json(json!({"command":"save_project","path":path}))
        .unwrap();
    engine
        .execute_json(json!({"command":"load_project","path":path}))
        .unwrap();
    std::fs::remove_file(&path).unwrap();
    open(&engine);
    assert_eq!(engine.snapshot().sequence, styled.sequence);
    assert_eq!(
        engine.snapshot().project.transcript,
        styled.project.transcript
    );
}

#[test]
fn saved_moment_clips_and_offsets_subtitles_without_changing_the_parent() {
    let engine = Engine::demo();
    open(&engine);
    engine.execute_json(generate()).unwrap();
    engine
        .execute_json(subtitle(
            json!({"op":"set_style","style":SubtitleStyle::blue()}),
        ))
        .unwrap();
    let parent = engine.snapshot().sequence.unwrap();
    // Both boundaries fall inside a word, with a silent gap between cues.
    engine
        .execute_json(json!({"command":"editor","action":{
            "op":"save_moment","start_ms":50,"end_ms":3100,"label":"Short cut"
        }}))
        .unwrap();
    let saved = engine.snapshot();
    assert_eq!(saved.sequence.as_ref(), Some(&parent));
    let marker = saved.project.markers.last().unwrap();
    let track = &saved.project.sequences[&marker.id].subtitles;
    assert_eq!(track.style, parent.subtitles.style);
    assert_eq!(track.cues.len(), 2);
    let first = &track.cues[0];
    assert_eq!((first.start_ms, first.end_ms), (0, 1020));
    assert_eq!((first.words[0].start_ms, first.words[0].end_ms), (0, 60));
    assert!(track.active(1020).is_none());
    let last = track.active(2750).unwrap();
    assert_eq!((last.start_ms, last.end_ms), (2750, 3050));
    assert_eq!(last.words.len(), 1);
    assert_eq!(last.text, "Wait");
    assert_eq!((last.words[0].start_ms, last.words[0].end_ms), (2750, 3050));
    assert!(track.active(3050).is_none());
    saved.project.validate().unwrap();
}

#[test]
fn shortening_the_program_and_undoing_it_restores_all_cues() {
    let engine = Engine::demo();
    open(&engine);
    engine.execute_json(generate()).unwrap();
    let original = engine.snapshot().sequence.unwrap();
    engine
        .execute_json(json!({"command":"editor","action":{"op":"apply","action":{
            "op":"split","id":original.segments[0].id,"at_ms":3100
        }}}))
        .unwrap();
    let split = engine.snapshot().sequence.unwrap();
    assert_eq!(split.subtitles, original.subtitles);
    engine
        .execute_json(json!({"command":"editor","action":{"op":"apply","action":{
            "op":"delete","id":split.segments[1].id,"ripple":false
        }}}))
        .unwrap();
    let shortened = engine.snapshot().sequence.unwrap();
    assert_eq!(shortened.duration_ms(), 3100);
    assert_eq!(shortened.subtitles.cues.len(), 2);
    assert_eq!(shortened.subtitles.cues[1].end_ms, 3100);
    engine
        .execute_json(json!({"command":"editor","action":{"op":"undo"}}))
        .unwrap();
    assert_eq!(engine.snapshot().sequence.unwrap(), split);
}

#[test]
fn preset_commands_preserve_project_history_and_validate_settings_atomically() {
    let engine = Engine::demo();
    open(&engine);
    let original = engine.snapshot();
    let save = |name: &str, style: SubtitleStyle| {
        engine.execute_json(json!({"command":"save_subtitle_preset","name":name,"style":style}))
    };
    let style = SubtitleStyle {
        font: "Menlo".into(),
        ..SubtitleStyle::blue()
    };
    save("Intro", style.clone()).unwrap();
    let saved = engine.snapshot();
    assert_eq!(saved.project, original.project);
    assert_eq!(
        saved.editor.unwrap().version,
        original.editor.unwrap().version
    );
    assert_eq!(saved.dirty, original.dirty);
    assert_eq!(saved.settings.subtitle_presets[0].style, style);
    assert!(original.settings.subtitle_presets.is_empty());
    for name in [
        "",
        " ",
        "intro",
        "Blue POP",
        "Comic gold",
        "Custom",
        "One\nTwo",
        &"a".repeat(65),
    ] {
        assert_eq!(
            save(name, style.clone()).unwrap_err().code,
            ErrorCode::Validation
        );
    }
    let mut invalid = json!(saved.settings);
    invalid["subtitle_presets"][0]["style"]["size"] = json!(0);
    assert!(
        engine
            .execute_json(json!({"command":"update_settings","settings":invalid}))
            .is_err()
    );
    let too_many: Vec<_> = (0..300)
        .map(|i| json!({"name":format!("Style {i}"),"style":style}))
        .collect();
    assert!(
        engine
            .execute_json(
                json!({"command":"update_settings","settings":{"subtitle_presets":too_many}})
            )
            .is_err()
    );
    assert_eq!(engine.status().settings, saved.settings);
}
