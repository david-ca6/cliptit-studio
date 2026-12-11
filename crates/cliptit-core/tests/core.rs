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

struct TestDir(PathBuf);
impl TestDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "cliptit-core-test-{}-{}",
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

fn small_project() -> Project {
    Project {
        id: "source-a".into(),
        title: "Test source".into(),
        duration_ms: 10_000,
        chat: vec![
            message("c0", "alice", 0, "hello duck"),
            message("c1", "alice", 999, "duck again"),
            message("c2", "bob", 1_000, "HELLO duck"),
            message("c3", "carol", 9_999, "the end"),
        ],
        transcript: vec![TranscriptSpan {
            id: "s1".into(),
            start_ms: 2_000,
            end_ms: 3_700,
            text: "I trusted that duck.".into(),
            words: vec![
                Word {
                    text: "I".into(),
                    start_ms: 2_000,
                    end_ms: 2_110,
                },
                Word {
                    text: "trusted".into(),
                    start_ms: 2_170,
                    end_ms: 2_630,
                },
                Word {
                    text: "that".into(),
                    start_ms: 2_710,
                    end_ms: 3_070,
                },
                Word {
                    text: "duck.".into(),
                    start_ms: 3_120,
                    end_ms: 3_700,
                },
            ],
        }],
        ..Project::default()
    }
}

#[test]
fn setup_check_reports_the_selected_environment_without_changing_editor_state() {
    let directory = TestDir::new();
    let engine = Engine::new(small_project()).with_helper_config(HelperConfig {
        native_asr_program: directory.path("missing-native-asr"),
        ..HelperConfig::default()
    });
    let before = serde_json::to_value(engine.snapshot()).unwrap();
    let report = engine
        .execute_json(json!({"command":"check_setup"}))
        .unwrap();
    assert_eq!(report["format_version"], 1);
    assert!(report["python"]["executable"].is_string());
    assert_eq!(report["programs"]["native_asr"], serde_json::Value::Null);
    assert_eq!(report["features"]["native_transcription"]["ready"], false);
    assert!(
        report["features"]["native_transcription"]["missing"]
            .as_array()
            .unwrap()
            .contains(&json!("native_asr"))
    );
    assert_eq!(serde_json::to_value(engine.snapshot()).unwrap(), before);
}

#[cfg(unix)]
#[test]
fn setup_check_stops_wrapper_descendants_that_keep_report_pipes_open() {
    let directory = TestDir::new();
    let script = directory.path("doctor wrapper.py");
    fs::write(
        &script,
        "import json,subprocess,sys\nsubprocess.Popen([sys.executable,'-c','import time; time.sleep(20)'])\nprint(json.dumps({'format_version':1,'features':{}}),flush=True)\n",
    )
    .unwrap();
    let engine = Engine::new(small_project()).with_helper_config(HelperConfig {
        python_program: "python3".into(),
        script_path: script,
        ..HelperConfig::default()
    });
    let started = Instant::now();
    let report = engine.check_setup().unwrap();
    assert_eq!(report["format_version"], 1);
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn zoom_uses_integer_bounds_after_float_rounding() {
    let engine = Engine::new(Project {
        duration_ms: (1_u64 << 53) + 3,
        ..Project::default()
    });
    engine
        .execute_json(json!({"command":"zoom","factor":1.0}))
        .unwrap();
    let status = engine.status();
    assert!(status.timeline.end_ms <= (1_u64 << 53) + 3);
}

fn message(id: &str, author: &str, time_ms: u64, text: &str) -> ChatMessage {
    ChatMessage {
        id: id.into(),
        author: author.into(),
        author_id: None,
        author_name: None,
        time_ms,
        text: text.into(),
    }
}

#[test]
fn empty_and_demo_projects_are_valid_and_demo_is_labeled() {
    Project::default().validate().unwrap();
    let demo = Engine::demo().snapshot().project;
    demo.validate().unwrap();
    assert!(demo.is_demo);
    assert_eq!(demo.duration_ms, 720_000);
    assert!(demo.title.contains("SYNTHETIC DEMO"));
    assert!(
        demo.transcript_provenance
            .unwrap()
            .model_id
            .contains("synthetic")
    );
    assert!(
        demo.classifications_provenance
            .unwrap()
            .model_id
            .contains("synthetic")
    );
}

#[test]
fn validation_preserves_original_word_timing_and_rejects_bad_intervals() {
    let project = small_project();
    project.validate().unwrap();
    let mut bad = project.clone();
    bad.transcript[0].words[1].start_ms = 1_999;
    assert_eq!(bad.validate().unwrap_err().code, ErrorCode::Validation);
    let mut overlap = project.clone();
    overlap.transcript[0].words[1].start_ms = 2_050;
    overlap.validate().unwrap();
    let mut zero_width = project.clone();
    zero_width.transcript[0].words[1].end_ms = zero_width.transcript[0].words[1].start_ms;
    zero_width.validate().unwrap();
    let mut bad = project.clone();
    bad.chat[1].time_ms = bad.duration_ms;
    assert!(bad.validate().is_err());
    let mut bad = project.clone();
    bad.chat[1].id = bad.chat[0].id.clone();
    assert!(bad.validate().is_err());
    let mut bad = project;
    bad.format_version += 1;
    assert_eq!(
        bad.validate().unwrap_err().code,
        ErrorCode::UnsupportedVersion
    );
}

#[test]
fn classification_bands_can_overlap_but_confidence_must_be_finite() {
    let mut project = small_project();
    project.classifications = vec![
        ClassificationBand {
            id: "a".into(),
            start_ms: 0,
            end_ms: 5_000,
            class_name: "Speech".into(),
            confidence: 0.9,
            class_id: Some(0),
        },
        ClassificationBand {
            id: "b".into(),
            start_ms: 1_000,
            end_ms: 6_000,
            class_name: "Music".into(),
            confidence: 0.6,
            class_id: Some(1),
        },
    ];
    project.validate().unwrap();
    project.classifications[1].confidence = f32::NAN;
    assert!(project.validate().is_err());
}

#[test]
fn invalid_import_rolls_back_project_and_editor_state() {
    let engine = Engine::new(small_project());
    engine
        .execute(Command::Seek { position_ms: 4_200 })
        .unwrap();
    engine
        .execute(Command::SelectRange {
            start_ms: 2_000,
            end_ms: 3_000,
        })
        .unwrap();
    let before = serde_json::to_value(engine.snapshot()).unwrap();
    let mut bad = small_project();
    bad.transcript[0].words[2].end_ms = 40_000;
    assert!(
        engine
            .execute(Command::ImportProject {
                project: Box::new(bad),
                discard_unsaved: false,
            })
            .is_err()
    );
    assert_eq!(serde_json::to_value(engine.snapshot()).unwrap(), before);
    assert!(
        engine
            .execute_json(json!({"command":"seek","position_ms":10001}))
            .is_err()
    );
    assert_eq!(serde_json::to_value(engine.snapshot()).unwrap(), before);
    assert!(
        engine
            .execute_json(json!({"command":"seek","position_ms":0,"typo":true}))
            .is_err()
    );
}

#[test]
fn project_roundtrip_is_lossless_and_malformed_load_is_atomic() {
    let dir = TestDir::new();
    let path = dir.path("project.cliptit.json");
    let project = small_project();
    project.save(&path).unwrap();
    assert_eq!(Project::load(&path).unwrap(), project);
    let engine = Engine::new(project.clone());
    let invalid = dir.path("invalid.json");
    fs::write(&invalid, "{\"format_version\":99}").unwrap();
    assert!(
        engine
            .execute(Command::LoadProject {
                path: invalid.to_string_lossy().into_owned(),
                discard_unsaved: false,
            })
            .is_err()
    );
    assert_eq!(engine.snapshot().project, project);
    engine
        .execute(Command::LoadProject {
            path: path.to_string_lossy().into_owned(),
            discard_unsaved: false,
        })
        .unwrap();
    engine.execute(Command::SaveProject { path: None }).unwrap();
    assert_eq!(
        Project::load(&path).unwrap().transcript[0].words[1].start_ms,
        2_170
    );
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 2);
}

#[test]
fn analytics_use_half_open_buckets_and_unique_stable_authors() {
    let mut project = small_project();
    project.chat[0].author_id = Some("same-author".into());
    project.chat[1].author_id = Some("same-author".into());
    project.chat[1].author = "renamed user".into();
    let buckets = chat_buckets(&project, 1_000, 0).unwrap();
    assert_eq!(buckets.len(), 10);
    assert_eq!(
        (buckets[0].message_count, buckets[0].unique_authors),
        (2, 1)
    );
    assert_eq!(
        (buckets[1].message_count, buckets[1].unique_authors),
        (1, 1)
    );
    assert_eq!(
        (
            buckets[9].start_ms,
            buckets[9].end_ms,
            buckets[9].message_count
        ),
        (9000, 10000, 1)
    );
    assert!(chat_buckets(&project, 0, 0).is_err());
    let shifted = chat_buckets(&project, 1_000, -1_000).unwrap();
    assert_eq!(shifted[0].message_count, 3);
    assert_eq!(adjusted_chat_time(0, i64::MIN, project.duration_ms), 0);
    assert_eq!(
        adjusted_chat_time(9_999, i64::MAX, project.duration_ms),
        9_999
    );
    assert_eq!(
        chat_buckets(&project, 3_000, 0)
            .unwrap()
            .last()
            .unwrap()
            .end_ms,
        10_000
    );
}

#[test]
fn windowed_chat_analytics_and_index_match_full_vod_across_offsets_boundaries_and_authors() {
    let mut project = Project {
        id: "window-equiv".into(),
        title: "Window equivalence".into(),
        duration_ms: 10_000,
        chat: vec![
            ChatMessage {
                id: "m0".into(),
                author: "old-name".into(),
                author_id: Some("stable-a".into()),
                author_name: Some("Alpha".into()),
                text: "zero".into(),
                time_ms: 0,
            },
            ChatMessage {
                id: "m1".into(),
                author: "renamed-alpha".into(),
                author_id: Some("stable-a".into()),
                author_name: Some("AlphaRenamed".into()),
                text: "end of first bucket".into(),
                time_ms: 999,
            },
            ChatMessage {
                id: "m2".into(),
                author: "fallback-author".into(),
                author_id: Some(String::new()),
                author_name: None,
                text: "exact boundary".into(),
                time_ms: 1_000,
            },
            ChatMessage {
                id: "m3".into(),
                author: "fallback-author".into(),
                author_id: None,
                author_name: None,
                text: "same fallback author".into(),
                time_ms: 1_500,
            },
            ChatMessage {
                id: "m4".into(),
                author: "charlie".into(),
                author_id: Some("stable-c".into()),
                author_name: None,
                text: "mid".into(),
                time_ms: 2_999,
            },
            ChatMessage {
                id: "m5".into(),
                author: "dana".into(),
                author_id: Some("stable-d".into()),
                author_name: None,
                text: "bucket boundary 3s".into(),
                time_ms: 3_000,
            },
            ChatMessage {
                id: "m6".into(),
                author: "erin".into(),
                author_id: Some("stable-e".into()),
                author_name: None,
                text: "late".into(),
                time_ms: 9_999,
            },
        ],
        ..Project::default()
    };
    project.validate().unwrap();
    let index = ChatAnalyticsIndex::new(&project);
    assert_eq!(index.duration_ms(), 10_000);
    assert_eq!(index.message_count(), 7);
    assert_eq!(index.unique_author_count(), 5);

    let delays = [
        i64::MIN,
        -20_000,
        -1_500,
        -1,
        0,
        1,
        500,
        1_500,
        20_000,
        i64::MAX,
    ];
    let bucket_sizes = [1_u64, 1_000, 3_000, 7_000, 10_000, 50_000];
    let ranges = [
        (0, 10_000),
        (0, 1_000),
        (1_000, 4_000),
        (500, 2_500),
        (1_500, 4_500),
        (999, 1_000),
        (1_000, 1_001),
        (9_500, 10_000),
        (8_000, 25_000),
        (5_000, 5_000),
        (6_000, 4_000),
        (10_000, 12_000),
    ];

    for bucket_ms in bucket_sizes {
        for delay_ms in delays {
            let full = chat_buckets(&project, bucket_ms, delay_ms).unwrap();
            assert_eq!(
                index.buckets(bucket_ms, delay_ms).unwrap(),
                full,
                "full index mismatch for bucket_ms={bucket_ms} delay_ms={delay_ms}"
            );
            for (start_ms, end_ms) in ranges {
                let expected: Vec<ChatBucket> = if start_ms >= end_ms {
                    Vec::new()
                } else {
                    full.iter()
                        .filter(|b| b.end_ms > start_ms && b.start_ms < end_ms)
                        .cloned()
                        .collect()
                };
                let windowed =
                    chat_buckets_in_range(&project, bucket_ms, delay_ms, start_ms, end_ms).unwrap();
                let indexed = index
                    .buckets_in_range(bucket_ms, delay_ms, start_ms, end_ms)
                    .unwrap();
                assert_eq!(
                    windowed, expected,
                    "windowed mismatch bucket_ms={bucket_ms} delay_ms={delay_ms} range=[{start_ms},{end_ms})"
                );
                assert_eq!(
                    indexed, expected,
                    "indexed mismatch bucket_ms={bucket_ms} delay_ms={delay_ms} range=[{start_ms},{end_ms})"
                );
            }
        }
    }

    // Zero bucket_ms validation matches across all entry points.
    assert_eq!(
        chat_buckets_in_range(&project, 0, 0, 0, 1_000)
            .unwrap_err()
            .code,
        ErrorCode::Validation
    );
    assert_eq!(
        index.buckets_in_range(0, 0, 0, 1_000).unwrap_err().code,
        ErrorCode::Validation
    );

    // Command::ChatAnalytics keeps identical full-VOD API semantics.
    let engine = Engine::new(project.clone());
    engine
        .execute(Command::SetChatDelay { delay_ms: 1_500 })
        .unwrap();
    let api_json = engine
        .execute(Command::ChatAnalytics { bucket_ms: 3_000 })
        .unwrap();
    let api_buckets: Vec<ChatBucket> = serde_json::from_value(api_json).unwrap();
    assert_eq!(api_buckets, chat_buckets(&project, 3_000, 1_500).unwrap());

    // Empty project returns empty buckets everywhere.
    let empty = Project::default();
    assert!(
        chat_buckets_in_range(&empty, 1_000, 0, 0, 1_000)
            .unwrap()
            .is_empty()
    );
    assert!(
        ChatAnalyticsIndex::new(&empty)
            .buckets_in_range(1_000, 0, 0, 1_000)
            .unwrap()
            .is_empty()
    );

    // Unvalidated unsorted chat still produces exact results for both chat_buckets and index.
    project.chat.reverse();
    let unsorted_full = chat_buckets(&project, 1_000, 500).unwrap();
    let unsorted_index = ChatAnalyticsIndex::new(&project);
    assert_eq!(unsorted_index.buckets(1_000, 500).unwrap(), unsorted_full);
    assert_eq!(
        unsorted_index
            .buckets_in_range(1_000, 500, 1_500, 4_500)
            .unwrap(),
        unsorted_full
            .into_iter()
            .filter(|b| b.end_ms > 1_500 && b.start_ms < 4_500)
            .collect::<Vec<_>>()
    );
}

#[test]
fn windowed_chat_analytics_bounds_buckets_and_matches_both_author_counting_paths() {
    // 24-hour source: full-VOD 10 ms buckets exceed MAX_CHAT_BUCKETS (8.64M > 1M),
    // while a 10-second viewport needs only 1,000 buckets and succeeds.
    let duration_ms = 24 * 3_600 * 1_000;
    let mut project = Project {
        id: "long-24h".into(),
        title: "Long source".into(),
        duration_ms,
        ..Project::default()
    };
    for i in 0..5_000_u64 {
        let time_ms = 43_200_000 + i * 2;
        let author = i % 120;
        project.chat.push(ChatMessage {
            id: format!("c-{i}"),
            author: format!("a-{author}"),
            author_id: Some(format!("id-{author}")),
            author_name: None,
            text: "msg".into(),
            time_ms,
        });
    }
    project.validate().unwrap();
    let index = ChatAnalyticsIndex::new(&project);

    assert_eq!(
        chat_buckets(&project, 10, 0).unwrap_err().code,
        ErrorCode::Validation
    );
    assert_eq!(
        chat_buckets_in_range(&project, 1, 0, 0, 2_000_000)
            .unwrap_err()
            .code,
        ErrorCode::Validation
    );

    let win = chat_buckets_in_range(&project, 10, 0, 43_200_000, 43_210_000).unwrap();
    let idx = index
        .buckets_in_range(10, 0, 43_200_000, 43_210_000)
        .unwrap();
    assert_eq!(win.len(), 1_000);
    assert_eq!(idx, win);
    assert_eq!(win.iter().map(|b| b.message_count).sum::<usize>(), 5_000);
    assert_eq!(win[0].message_count, 5);
    assert_eq!(win[0].unique_authors, 5);

    // Exercise both ChatAnalyticsIndex scratch paths:
    // - visible_messages (5000) >= unique_authors (120) -> stamp table
    // - visible_messages (25) < unique_authors (120) -> compact per-bucket sort buffer
    let full_1s = chat_buckets(&project, 1_000, 0).unwrap();
    let narrow_win = chat_buckets_in_range(&project, 1_000, 0, 43_200_000, 43_200_050).unwrap();
    let narrow_idx = index
        .buckets_in_range(1_000, 0, 43_200_000, 43_200_050)
        .unwrap();
    let expected_narrow: Vec<ChatBucket> = full_1s
        .into_iter()
        .filter(|b| b.end_ms > 43_200_000 && b.start_ms < 43_200_050)
        .collect();
    assert_eq!(narrow_win.len(), 1);
    assert_eq!(narrow_win, expected_narrow);
    assert_eq!(narrow_idx, expected_narrow);
}

#[test]
fn search_returns_exact_text_original_word_time_and_consistent_chat_offset() {
    let engine = Engine::new(small_project());
    let results = engine.search("DUCK", SearchSource::All, 2, 1).unwrap();
    assert_eq!(results.total, 4);
    assert_eq!(results.hits.len(), 2);
    assert_eq!(results.hits[0].id, "c1");
    let results = engine
        .search("trusted", SearchSource::Transcript, 100, 0)
        .unwrap();
    assert_eq!(results.hits[0].text, "I trusted that duck.");
    assert_eq!(results.hits[0].time_ms, 2_170);
    assert_eq!(results.hits[0].word_index, Some(1));
    engine
        .execute(Command::SetChatDelay { delay_ms: 500 })
        .unwrap();
    let results = engine.search("HELLO", SearchSource::Chat, 100, 0).unwrap();
    assert_eq!(
        results
            .hits
            .iter()
            .map(|hit| hit.time_ms)
            .collect::<Vec<_>>(),
        vec![500, 1500]
    );
    assert_eq!(engine.chat_analytics(1_000).unwrap()[1].message_count, 2);
    assert!(engine.search("duck", SearchSource::All, 0, 0).is_err());
    assert_eq!(
        engine
            .search("   ", SearchSource::All, 10, 0)
            .unwrap()
            .total,
        0
    );
}

#[test]
fn phrase_search_seeks_the_matching_occurrence_of_a_repeated_word() {
    let mut project = small_project();
    project.transcript[0] = TranscriptSpan {
        id: "repeat".into(),
        start_ms: 1_000,
        end_ms: 5_000,
        text: "duck, duck says hi".into(),
        words: vec![
            Word {
                text: "duck,".into(),
                start_ms: 1_000,
                end_ms: 1_750,
            },
            Word {
                text: "duck".into(),
                start_ms: 2_000,
                end_ms: 2_900,
            },
            Word {
                text: "says".into(),
                start_ms: 3_100,
                end_ms: 3_700,
            },
            Word {
                text: "hi".into(),
                start_ms: 4_000,
                end_ms: 5_000,
            },
        ],
    };
    let engine = Engine::new(project);
    let hits = engine
        .search("duck says", SearchSource::Transcript, 10, 0)
        .unwrap()
        .hits;
    assert_eq!(hits[0].time_ms, 2_000);
    assert_eq!(hits[0].word_index, Some(1));
}

#[test]
fn transport_uses_shared_time_and_distinguishes_seeks_from_decode_sync() {
    let engine = Engine::new(small_project());
    let clone = engine.clone();
    engine
        .execute(Command::Seek { position_ms: 7_000 })
        .unwrap();
    let revision = clone.snapshot().transport.seek_revision;
    clone
        .execute(Command::SyncPosition {
            position_ms: 7_100,
            seek_revision: None,
        })
        .unwrap();
    assert_eq!(engine.snapshot().transport.position_ms, 7_100);
    assert_eq!(engine.snapshot().transport.seek_revision, revision);
    engine.execute(Command::SetRate { rate: 2.0 }).unwrap();
    engine.execute(Command::Play).unwrap();
    thread::sleep(Duration::from_millis(30));
    let live = engine.snapshot();
    assert!(live.transport.position_ms > 7_100);
    engine.execute(Command::Pause).unwrap();
    let paused = engine.snapshot().transport.position_ms;
    thread::sleep(Duration::from_millis(10));
    assert_eq!(engine.snapshot().transport.position_ms, paused);
    engine
        .execute(Command::Seek { position_ms: 9_999 })
        .unwrap();
    engine.execute(Command::Play).unwrap();
    thread::sleep(Duration::from_millis(10));
    assert_eq!(engine.snapshot().transport.position_ms, 10_000);
    assert!(!engine.snapshot().transport.playing);
    assert!(engine.execute(Command::SetRate { rate: f64::NAN }).is_err());
    assert!(
        Engine::new(Project::default())
            .execute(Command::Play)
            .is_err()
    );
}

#[test]
fn external_transport_clock_holds_position_and_fences_stale_decoder_updates() {
    let engine = Engine::new(small_project());
    engine
        .execute(Command::Seek { position_ms: 7_000 })
        .unwrap();
    let revision = engine.status().transport.seek_revision;
    engine
        .execute(Command::SetTransportClock { external: true })
        .unwrap();
    engine.execute(Command::Play).unwrap();
    thread::sleep(Duration::from_millis(30));
    assert_eq!(engine.status().transport.position_ms, 7_000);
    engine
        .execute(Command::SyncPosition {
            position_ms: 7_100,
            seek_revision: Some(revision),
        })
        .unwrap();
    engine
        .execute(Command::Seek { position_ms: 8_000 })
        .unwrap();
    assert_eq!(
        engine
            .execute(Command::SyncPosition {
                position_ms: 7_200,
                seek_revision: Some(revision)
            })
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    assert_eq!(engine.status().transport.position_ms, 8_000);
    let current = engine.status().transport.seek_revision;
    engine
        .execute(Command::SyncPosition {
            position_ms: 8_100,
            seek_revision: Some(current),
        })
        .unwrap();
    assert_eq!(engine.status().transport.position_ms, 8_100);
    engine
        .execute(Command::SetTransportClock { external: false })
        .unwrap();
    thread::sleep(Duration::from_millis(20));
    assert!(engine.status().transport.position_ms > 8_100);
}

#[test]
fn saving_a_new_path_updates_editor_revision_without_changing_project_revision() {
    let dir = TestDir::new();
    let engine = Engine::new(small_project());
    let before = engine.status();
    engine
        .execute(Command::SaveProject {
            path: Some(dir.path("saved.json").to_string_lossy().into_owned()),
        })
        .unwrap();
    let after = engine.status();
    assert!(after.revision > before.revision);
    assert_eq!(after.project_revision, before.project_revision);
    assert!(after.project_path.unwrap().ends_with("saved.json"));
}

#[test]
fn chat_and_analysis_jobs_require_media_before_starting_any_helper() {
    let engine = Engine::new(Project::default());
    for operation in [
        HelperOperation::DownloadChat,
        HelperOperation::Waveform,
        HelperOperation::Transcribe,
        HelperOperation::Classify,
    ] {
        let mut request = JobRequest::new(operation);
        request.url = Some("https://youtube.com/watch?v=test".into());
        request.input_path = Some("source.mp4".into());
        let error = engine.execute(Command::StartJob { request }).unwrap_err();
        assert_eq!(error.code, ErrorCode::Validation);
        assert!(error.message.contains("media first"));
    }
    assert!(engine.status().jobs.is_empty());
}

#[test]
fn selection_markers_and_zoom_share_validation() {
    let engine = Engine::new(small_project());
    let marker = engine
        .execute(Command::AddMarker {
            consume_in_revision: None,
            expected_generation: None,
            start_ms: 2_000,
            end_ms: Some(4_000),
            label: "Reveal".into(),
            color: None,
        })
        .unwrap();
    let id = marker["id"].as_str().unwrap().to_owned();
    engine
        .execute(Command::SelectRange {
            start_ms: 2_000,
            end_ms: 4_000,
        })
        .unwrap();
    engine
        .execute(Command::Zoom {
            factor: 2.0,
            anchor_ms: Some(3_000),
        })
        .unwrap();
    assert_eq!(
        engine.snapshot().timeline,
        Timeline {
            start_ms: 500,
            end_ms: 5_500
        }
    );
    assert!(
        engine
            .execute(Command::UpdateMarker {
                expected_generation: None,
                id: id.clone(),
                start_ms: Some(2_000),
                end_ms: Some(12_000),
                label: Some("Bad".into()),
                color: None,
            })
            .is_err()
    );
    assert_eq!(engine.snapshot().project.markers[0].label, "Reveal");
    engine
        .execute(Command::DeleteMarker {
            id,
            expected_generation: None,
        })
        .unwrap();
    assert!(engine.snapshot().project.markers.is_empty());
    assert!(
        engine
            .execute(Command::SetZoom {
                start_ms: 10,
                end_ms: 10
            })
            .is_err()
    );
}

#[test]
fn legacy_marker_labels_survive_loading_resaving_and_other_field_edits() {
    let dir = TestDir::new();
    for (index, label) in ["a\nb".to_owned(), "x".repeat(501)].into_iter().enumerate() {
        let mut project = small_project();
        project.markers = vec![cliptit_core::Marker {
            id: "legacy".into(),
            start_ms: 1,
            end_ms: 2,
            label: label.clone(),
            color: None,
        }];
        let path = dir.path(&format!("legacy-{index}.json"));
        project.save(&path).unwrap();
        let engine = Engine::new(Project::load(&path).unwrap());
        engine
            .execute_json(json!({"command":"update_marker","id":"legacy","color":"#71DED5"}))
            .unwrap();
        let edited = engine.snapshot().project;
        assert_eq!(edited.markers[0].label, label);
        assert_eq!(edited.markers[0].color.as_deref(), Some("#71DED5"));
        edited.save(&path).unwrap();
        assert_eq!(Project::load(&path).unwrap(), edited);
        assert!(
            engine
                .execute_json(json!({"command":"update_marker","id":"legacy","label":label}))
                .is_err()
        );
    }
}

#[test]
fn marker_commands_reject_a_replaced_project_instance_under_the_lock() {
    let engine = Engine::demo();
    let opened = engine.snapshot();
    let marker_id = opened.project.markers[0].id.clone();
    engine
        .execute_json(
            json!({"command":"import_project","project":opened.project,"discard_unsaved":true}),
        )
        .unwrap();
    let reloaded = engine.snapshot();
    assert_ne!(opened.project_generation, reloaded.project_generation);
    for command in [
        json!({"command":"add_marker","start_ms":1,"expected_generation":opened.project_generation}),
        json!({"command":"update_marker","id":marker_id,"label":"Stale draft","expected_generation":opened.project_generation}),
        json!({"command":"delete_marker","id":marker_id,"expected_generation":opened.project_generation}),
    ] {
        assert_eq!(
            engine.execute_json(command).unwrap_err().code,
            ErrorCode::Conflict
        );
        assert_eq!(engine.snapshot().project, reloaded.project);
    }
}

#[test]
fn settings_default_to_api_off_and_serialize_without_runtime_secret() {
    let dir = TestDir::new();
    let path = dir.path("settings.json");
    let settings = Settings::load(&path).unwrap();
    assert_eq!(settings, Settings::default());
    assert!(!settings.scripting_api_enabled);
    assert!(settings.follow_playhead);
    fs::write(&path, "{\"chat_delay_ms\":-1200}").unwrap();
    let mut settings = Settings::load(&path).unwrap();
    assert_eq!(settings.chat_delay_ms, -1200);
    assert!(!settings.scripting_api_enabled);
    settings.scripting_api_enabled = true;
    settings.save(&path).unwrap();
    assert_eq!(Settings::load(&path).unwrap(), settings);
    assert!(!fs::read_to_string(&path).unwrap().contains("token"));
}

#[test]
fn helper_artifacts_validate_and_fence_results_before_mutation() {
    let dir = TestDir::new();
    let path = dir.path("artifact.json");
    let engine = Engine::new(small_project());
    let payload = json!({"format_version":1,"kind":"chat","source_id":"source-a","data":{"chat":[{"id":"new","author":"viewer","text":"fresh chat","time_ms":3210}]}});
    fs::write(&path, serde_json::to_vec(&payload).unwrap()).unwrap();
    engine
        .execute(Command::ImportArtifact {
            path: path.to_string_lossy().into_owned(),
            discard_unsaved: false,
        })
        .unwrap();
    assert_eq!(engine.snapshot().project.chat[0].id, "new");
    let before = engine.snapshot().project;
    let mut invalid = payload.clone();
    invalid["source_id"] = json!("old-source");
    fs::write(&path, serde_json::to_vec(&invalid).unwrap()).unwrap();
    assert_eq!(
        engine
            .execute(Command::ImportArtifact {
                path: path.to_string_lossy().into_owned(),
                discard_unsaved: false,
            })
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    assert_eq!(engine.snapshot().project, before);
    let mut invalid = payload;
    invalid["data"]["chat"][0]["time_ms"] = json!(10001);
    fs::write(&path, serde_json::to_vec(&invalid).unwrap()).unwrap();
    assert!(
        engine
            .execute(Command::ImportArtifact {
                path: path.to_string_lossy().into_owned(),
                discard_unsaved: false,
            })
            .is_err()
    );
    assert_eq!(engine.snapshot().project, before);
}

#[test]
fn background_helpers_preserve_errors_and_apply_success_without_holding_state_lock() {
    let dir = TestDir::new();
    let script = dir.path("helper with spaces.py");
    fs::write(&script,r#"import argparse,json,pathlib,sys,time
p=argparse.ArgumentParser();p.add_argument('operation');p.add_argument('--request');p.add_argument('--output');a=p.parse_args()
r=json.loads(pathlib.Path(a.request).read_text());assert r['duration_ms']==10000
time.sleep(0.12)
if r.get('language')=='fail':
    out={'format_version':1,'kind':'transcript','source_id':r['source_id'],'error':{'code':'model_not_provisioned','message':'Select local weights','details':'fixture details'}}
    pathlib.Path(a.output).write_text(json.dumps(out));sys.exit(3)
out={'format_version':1,'kind':'chat','source_id':r['source_id'],'data':{'chat':[{'id':'job-chat','author':'a','text':'job finished','time_ms':100}]}}
pathlib.Path(a.output).write_text(json.dumps(out))
"#).unwrap();
    let config = HelperConfig {
        python_program: "python3".into(),
        script_path: script,
        work_dir: dir.path("job storage"),
        ..HelperConfig::default()
    };
    let engine = Engine::new(small_project()).with_helper_config(config);
    let mut request = JobRequest::new(HelperOperation::DownloadChat);
    request.url = Some("https://youtube.com/watch?v=test".into());
    request.input_path = Some("name with spaces; $(touch must-not-exist).mp4".into());
    let start = Instant::now();
    let id = engine
        .execute(Command::StartJob {
            request: request.clone(),
        })
        .unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_owned();
    engine
        .execute(Command::Seek { position_ms: 5_000 })
        .unwrap();
    assert!(start.elapsed() < Duration::from_secs(1));
    let job = wait_job(&engine, &id);
    assert_eq!(job.status, JobStatus::Succeeded);
    assert_eq!(engine.snapshot().project.chat[0].id, "job-chat");
    assert_eq!(
        engine
            .execute(Command::CancelJob { id: id.clone() })
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
    request.language = Some("fail".into());
    let id = engine.execute(Command::StartJob { request }).unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let job = wait_job(&engine, &id);
    assert_eq!(job.status, JobStatus::Failed);
    let error = job.error.unwrap();
    assert!(error.message.contains("model_not_provisioned"));
    assert_eq!(error.details.unwrap()["details"], "fixture details");
    assert!(!dir.path("must-not-exist").exists());
}

#[test]
fn late_helper_results_do_not_mutate_a_replaced_source() {
    let dir = TestDir::new();
    let script = dir.path("slow.py");
    fs::write(&script,r#"import argparse,json,pathlib,time
p=argparse.ArgumentParser();p.add_argument('operation');p.add_argument('--request');p.add_argument('--output');a=p.parse_args();r=json.loads(pathlib.Path(a.request).read_text());time.sleep(.15)
pathlib.Path(a.output).write_text(json.dumps({'format_version':1,'kind':'chat','source_id':r['source_id'],'data':{'chat':[]}}))
"#).unwrap();
    let engine = Engine::new(small_project()).with_helper_config(HelperConfig {
        python_program: "python3".into(),
        script_path: script,
        work_dir: dir.path("jobs"),
        ..HelperConfig::default()
    });
    let mut request = JobRequest::new(HelperOperation::DownloadChat);
    request.url = Some("https://youtube.com/watch?v=test".into());
    request.input_path = Some("source.mp4".into());
    let id = engine.execute(Command::StartJob { request }).unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_owned();
    engine
        .execute(Command::ImportProject {
            project: Box::new(small_project()),
            discard_unsaved: true,
        })
        .unwrap();
    let job = wait_job(&engine, &id);
    assert_eq!(job.status, JobStatus::Cancelled);
    assert_eq!(engine.snapshot().project.chat.len(), 4);
}

#[test]
fn explicit_cancel_stops_a_running_helper() {
    let dir = TestDir::new();
    let script = dir.path("slow.py");
    fs::write(&script, "import time\ntime.sleep(30)\n").unwrap();
    let engine = Engine::new(small_project()).with_helper_config(HelperConfig {
        python_program: "python3".into(),
        script_path: script,
        work_dir: dir.path("jobs"),
        ..HelperConfig::default()
    });
    let mut request = JobRequest::new(HelperOperation::Waveform);
    request.input_path = Some("source.mp4".into());
    let id = engine.execute(Command::StartJob { request }).unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_owned();
    thread::sleep(Duration::from_millis(40));
    engine
        .execute(Command::CancelJob { id: id.clone() })
        .unwrap();
    assert_eq!(wait_job(&engine, &id).status, JobStatus::Cancelled);
}

#[test]
fn application_shutdown_cancels_helpers_and_blocks_new_jobs() {
    let dir = TestDir::new();
    let script = dir.path("slow.py");
    fs::write(&script, "import time\ntime.sleep(30)\n").unwrap();
    let engine = Engine::new(small_project()).with_helper_config(HelperConfig {
        script_path: script,
        work_dir: dir.path("jobs"),
        ..HelperConfig::default()
    });
    let mut request = JobRequest::new(HelperOperation::Waveform);
    request.input_path = Some("source.mp4".into());
    engine
        .execute(Command::StartJob {
            request: request.clone(),
        })
        .unwrap();
    thread::sleep(Duration::from_millis(40));
    assert!(engine.shutdown_jobs());
    assert_eq!(engine.snapshot().jobs[0].status, JobStatus::Cancelled);
    assert_eq!(
        engine
            .execute(Command::StartJob { request })
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
}

#[cfg(unix)]
#[test]
fn forced_cancel_stops_descendants_while_python_is_blocked_in_native_code() {
    let dir = TestDir::new();
    let script = dir.path("blocked helper.py");
    let helper_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../helpers");
    let helper_literal = serde_json::to_string(&helper_dir.to_string_lossy()).unwrap();
    let fixture = format!(
        r#"import argparse,ctypes,json,pathlib,signal,sys
sys.path.insert(0,{helper_literal})
import cliptit_helper as helper
p=argparse.ArgumentParser();p.add_argument('operation');p.add_argument('--request');p.add_argument('--output');a=p.parse_args();r=json.loads(pathlib.Path(a.request).read_text())
child=helper.start_process([sys.executable,'-c','import time;time.sleep(60)'])
pathlib.Path(r['output_dir'],'child.pid').write_text(str(child.pid))
signal.signal(signal.SIGTERM,lambda *_:None)
while True:ctypes.CDLL(None).sleep(60)
"#
    );
    fs::write(&script, fixture).unwrap();
    let work_dir = dir.path("jobs");
    let engine = Engine::new(small_project()).with_helper_config(HelperConfig {
        script_path: script,
        work_dir: work_dir.clone(),
        ..HelperConfig::default()
    });
    let mut request = JobRequest::new(HelperOperation::Waveform);
    request.input_path = Some("source.mp4".into());
    let id = engine.execute(Command::StartJob { request }).unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let pid_path = work_dir.join(&id).join("child.pid");
    let deadline = Instant::now() + Duration::from_secs(3);
    while !pid_path.exists() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    let pid: i32 = fs::read_to_string(pid_path).unwrap().parse().unwrap();
    struct ChildCleanup(i32);
    impl Drop for ChildCleanup {
        fn drop(&mut self) {
            unsafe {
                libc::kill(self.0, libc::SIGKILL);
            }
        }
    }
    let _cleanup = ChildCleanup(pid);
    engine
        .execute(Command::CancelJob { id: id.clone() })
        .unwrap();
    assert_eq!(wait_job(&engine, &id).status, JobStatus::Cancelled);
    let state = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "stat="])
        .output()
        .unwrap();
    let state = String::from_utf8_lossy(&state.stdout);
    assert!(
        state.trim().is_empty() || state.trim().starts_with('Z'),
        "descendant is still running: {state}"
    );
}

fn wait_job(engine: &Engine, id: &str) -> Job {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let job = engine
            .snapshot()
            .jobs
            .into_iter()
            .find(|job| job.id == id)
            .unwrap();
        if !matches!(job.status, JobStatus::Queued | JobStatus::Running) {
            return job;
        }
        assert!(Instant::now() < deadline, "job did not finish: {job:?}");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn source_timestamps_format_without_float_rounding() {
    assert_eq!(format_time(0), "00:00.000");
    assert_eq!(format_time(61_234), "01:01.234");
    assert_eq!(format_time(3_661_234), "01:01:01.234");
}

#[test]
fn lightweight_status_distinguishes_project_changes_from_transport_changes() {
    let engine = Engine::new(small_project());
    let before = engine.status();
    engine.execute(Command::Seek { position_ms: 1234 }).unwrap();
    let after = engine.status();
    assert!(after.revision > before.revision);
    assert_eq!(after.project_revision, before.project_revision);
    engine
        .execute(Command::AddMarker {
            consume_in_revision: None,
            expected_generation: None,
            start_ms: 100,
            end_ms: Some(200),
            label: "New".into(),
            color: None,
        })
        .unwrap();
    assert!(engine.status().project_revision > after.project_revision);
    assert_eq!(
        engine.status().project_revision,
        engine.snapshot().project_revision
    );
    assert!(
        serde_json::to_value(engine.status())
            .unwrap()
            .get("project")
            .is_none()
    );
}

#[cfg(unix)]
#[test]
fn gguf_transcription_runs_native_binary_and_preserves_native_word_times() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TestDir::new();
    let script = dir.path("native asr fixture");
    fs::write(&script,r#"#!/usr/bin/env python3
import argparse,json,pathlib
p=argparse.ArgumentParser()
for k in ['input','model','family','output','source-id','language','chunk-ms','source-duration-ms']:p.add_argument('--'+k)
a=p.parse_args();assert a.family=='parakeet';assert a.model.endswith('.gguf');assert a.source_duration_ms=='10000'
pathlib.Path(a.output).write_text(json.dumps({'format_version':1,'kind':'transcript','source_id':a.source_id,'data':{'spans':[{'id':'native-span','start_ms':111,'end_ms':765,'text':'Native timing','words':[{'text':'Native','start_ms':111,'end_ms':287},{'text':'timing','start_ms':410,'end_ms':765}]}],'provenance':{'model_id':'native-fixture','runtime':'fixture','timestamp_granularity':'word'}}}))
"#).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let config = HelperConfig {
        script_path: dir.path("missing-python-helper.py"),
        native_asr_program: script,
        work_dir: dir.path("jobs"),
        ..HelperConfig::default()
    };
    let engine = Engine::new(small_project()).with_helper_config(config);
    let mut request = JobRequest::new(HelperOperation::Transcribe);
    request.input_path = Some("recording with spaces.mp4".into());
    request.model_path = Some("local model.gguf".into());
    request.model = Some("parakeet-v3".into());
    let id = engine.execute(Command::StartJob { request }).unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(wait_job(&engine, &id).status, JobStatus::Succeeded);
    let snapshot = engine.snapshot();
    assert_eq!(snapshot.project.transcript[0].words[1].start_ms, 410);
    assert_eq!(
        snapshot.project.transcript_provenance.unwrap().runtime,
        "fixture"
    );
}

#[test]
fn markers_support_points_optional_labels_colors_and_partial_updates() {
    let engine = Engine::new(small_project());
    // Old command shape still works.
    let range = engine
        .execute_json(json!({"command":"add_marker","start_ms":1000,"end_ms":2000,"label":"Old"}))
        .unwrap();
    assert!(range.get("color").is_none());
    // A point marker with no label and a lowercase color.
    let point = engine
        .execute_json(json!({"command":"add_marker","start_ms":5000,"color":"#a1b2c3"}))
        .unwrap();
    assert_eq!(point["start_ms"], 5000);
    assert_eq!(point["end_ms"], 5000);
    assert_eq!(point["label"], "");
    assert_eq!(point["color"], "#A1B2C3");
    let id = point["id"].as_str().unwrap().to_owned();
    // A point at the source end is valid.
    engine
        .execute_json(json!({"command":"add_marker","start_ms":10000}))
        .unwrap();
    for bad in [
        json!({"command":"add_marker","start_ms":3000,"end_ms":2000}),
        json!({"command":"add_marker","start_ms":10001}),
        json!({"command":"add_marker","start_ms":1,"color":"amber"}),
        json!({"command":"add_marker","start_ms":1,"color":"#12345"}),
        json!({"command":"add_marker","start_ms":1,"label":"a\nb"}),
        json!({"command":"add_marker","start_ms":1,"label":"x".repeat(501)}),
    ] {
        assert!(engine.execute_json(bad.clone()).is_err(), "{bad}");
    }
    // Update only the label: time and color stay.
    engine
        .execute_json(json!({"command":"update_marker","id":id,"label":"Laugh"}))
        .unwrap();
    let marker = |engine: &Engine| {
        engine
            .snapshot()
            .project
            .markers
            .into_iter()
            .find(|marker| marker.id == id)
            .unwrap()
    };
    let current = marker(&engine);
    assert_eq!((current.start_ms, current.end_ms), (5000, 5000));
    assert_eq!(current.color.as_deref(), Some("#A1B2C3"));
    assert!(current.is_point());
    // Move by start alone keeps the length (zero for a point).
    engine
        .execute_json(json!({"command":"update_marker","id":id,"start_ms":6000}))
        .unwrap();
    assert_eq!(
        (marker(&engine).start_ms, marker(&engine).end_ms),
        (6000, 6000)
    );
    // Extend to a range, then clear the color with an explicit null.
    engine
        .execute_json(json!({"command":"update_marker","id":id,"end_ms":7000,"color":null}))
        .unwrap();
    let current = marker(&engine);
    assert_eq!((current.start_ms, current.end_ms), (6000, 7000));
    assert_eq!(current.color, None);
    assert_eq!(current.label, "Laugh");
    assert!(
        engine
            .execute_json(json!({"command":"update_marker","id":id,"color":"red"}))
            .is_err()
    );
    // Old project files without color or label still load, and points persist.
    let mut stored = serde_json::to_value(engine.snapshot().project).unwrap();
    stored["markers"][0]
        .as_object_mut()
        .unwrap()
        .remove("label");
    let project: Project = serde_json::from_value(stored).unwrap();
    project.validate().unwrap();
    assert_eq!(project.markers[0].label, "");
    let bad: Result<Project, _> = serde_json::from_value({
        let mut value = serde_json::to_value(&project).unwrap();
        value["markers"][0]["color"] = json!("blue");
        value
    });
    assert!(bad.unwrap().validate().is_err());
}

#[test]
fn reverse_rates_and_frame_steps_use_integer_source_time() {
    let engine = Engine::new(small_project());
    assert!(engine.execute(Command::SetRate { rate: -0.05 }).is_err());
    assert!(engine.execute(Command::SetRate { rate: -9.0 }).is_err());
    engine.execute(Command::SetRate { rate: -0.5 }).unwrap();
    // Reverse play at zero stays paused.
    engine.execute(Command::Play).unwrap();
    assert!(!engine.status().transport.playing);
    engine
        .execute(Command::Seek { position_ms: 5_000 })
        .unwrap();
    engine.execute(Command::Play).unwrap();
    assert!(engine.status().transport.playing);
    std::thread::sleep(std::time::Duration::from_millis(60));
    let position = engine.status().transport.position_ms;
    assert!(position < 5_000 && position > 4_000, "{position}");
    engine.execute(Command::Pause).unwrap();

    // Default 30 fps: frame 150 starts at 5000 ms.
    engine
        .execute(Command::Seek { position_ms: 5_000 })
        .unwrap();
    engine.execute(Command::StepFrames { frames: 1 }).unwrap();
    assert_eq!(engine.status().transport.position_ms, 5_034);
    engine.execute(Command::StepFrames { frames: -1 }).unwrap();
    assert_eq!(engine.status().transport.position_ms, 5_000);
    engine.execute(Command::StepFrames { frames: -1 }).unwrap();
    assert_eq!(engine.status().transport.position_ms, 4_967);
    // Media frame rate from the decoder.
    engine
        .execute_json(json!({"command":"set_frame_rate","frame_rate":25.0}))
        .unwrap();
    engine
        .execute(Command::Seek { position_ms: 1_000 })
        .unwrap();
    engine.execute(Command::StepFrames { frames: 1 }).unwrap();
    assert_eq!(engine.status().transport.position_ms, 1_040);
    engine.execute(Command::StepFrames { frames: -2 }).unwrap();
    assert_eq!(engine.status().transport.position_ms, 960);
    // Steps clamp to the source and pause playback.
    engine.execute(Command::Play).unwrap();
    engine
        .execute(Command::StepFrames { frames: -1_000 })
        .unwrap();
    let status = engine.status();
    assert_eq!(status.transport.position_ms, 0);
    assert!(!status.transport.playing);
    engine
        .execute(Command::StepFrames { frames: 1_000 })
        .unwrap();
    assert_eq!(engine.status().transport.position_ms, 10_000);
    assert!(
        engine
            .execute_json(json!({"command":"set_frame_rate","frame_rate":0}))
            .is_err()
    );
    engine
        .execute_json(json!({"command":"set_frame_rate","frame_rate":null}))
        .unwrap();
    assert_eq!(engine.status().transport.frame_rate, None);
}

#[test]
fn frame_step_math_handles_drop_frame_rates() {
    let fps = 30_000.0 / 1_001.0;
    let mut position = 0;
    for _ in 0..1_000 {
        let next = cliptit_core::step_frame_position(position, 1, fps, u64::MAX);
        assert!(next > position);
        assert_eq!(
            cliptit_core::step_frame_position(next, -1, fps, u64::MAX),
            position
        );
        position = next;
    }
    // 1000 frames at 29.97 fps last 33366.67 ms.
    assert_eq!(position, 33_367);
}

#[test]
fn pending_in_survives_empty_out_and_saves_once_without_changing_source_data() {
    let engine = Engine::new(small_project());
    let before = engine.snapshot();
    let run = |command| engine.execute_json(command);
    assert!(run(json!({"command":"set_out"})).is_err());
    run(json!({"command":"seek","position_ms":8500})).unwrap();
    run(json!({"command":"set_in"})).unwrap();
    assert!(run(json!({"command":"set_out"})).is_err());
    assert_eq!(engine.status().pending_in_ms, Some(8500));
    run(json!({"command":"seek","position_ms":1234})).unwrap();
    run(json!({"command":"set_out"})).unwrap();
    let range = TimeRange {
        start_ms: 1234,
        end_ms: 8500,
    };
    assert_eq!(engine.status().selection, Some(range));
    assert_eq!(engine.status().pending_in_ms, None);
    assert!(!engine.status().dirty);
    for command in [
        json!({"command":"save_selection","expected_selection":{"start_ms":1000,"end_ms":8500}}),
        json!({"command":"save_selection","expected_generation":before.project_generation+1}),
    ] {
        assert_eq!(run(command).unwrap_err().code, ErrorCode::Conflict);
    }
    let marker = run(json!({"command":"save_selection","expected_selection":range})).unwrap();
    assert_eq!(marker["start_ms"], 1234);
    assert_eq!(marker["end_ms"], 8500);
    assert!(run(json!({"command":"save_selection"})).is_err());
    let after = engine.snapshot();
    assert!(after.dirty);
    assert_eq!(after.source_revision, before.source_revision);
    assert_eq!(
        after.project.markers.len(),
        before.project.markers.len() + 1
    );
    assert_eq!(after.project.transcript, before.project.transcript);
    assert_eq!(after.selection, None);
    let dir = TestDir::new();
    let path = dir.path("clips.json");
    run(json!({"command":"save_project","path":path})).unwrap();
    run(json!({"command":"set_in"})).unwrap();
    run(json!({"command":"load_project","path":path})).unwrap();
    let reloaded = engine.snapshot();
    assert!(reloaded.source_revision > after.source_revision);
    assert_eq!(reloaded.pending_in_ms, None);
    assert_eq!(reloaded.project.markers, after.project.markers);
}

#[test]
fn range_preview_stops_at_out_and_fences_late_decoder_samples() {
    let engine = Engine::new(small_project());
    let run = |command| engine.execute_json(command);
    run(json!({"command":"set_transport_clock","external":true})).unwrap();
    run(json!({"command":"set_rate","rate":-2.0})).unwrap();
    run(json!({"command":"set_in"})).unwrap();
    let preview = json!({"command":"play_range","start_ms":250,"end_ms":1250});
    run(preview.clone()).unwrap();
    let t = engine.status().transport;
    assert_eq!(t.position_ms, 250);
    assert_eq!(t.rate, 1.0);
    assert!(t.playing);
    assert_eq!(t.preview_end_ms, Some(1250));
    assert!(run(json!({"command":"play_range","start_ms":1,"end_ms":1})).is_err());
    assert_eq!(engine.status().transport, t);
    let sample =
        json!({"command":"sync_position","position_ms":1501,"seek_revision":t.seek_revision});
    run(sample.clone()).unwrap();
    let t = engine.status().transport;
    assert_eq!(t.position_ms, 1250);
    assert_eq!(t.preview_end_ms, None);
    assert!(!t.playing);
    assert_eq!(run(sample).unwrap_err().code, ErrorCode::Conflict);
    assert_eq!(engine.status().pending_in_ms, Some(0));
    for cancel in [
        json!({"command":"seek","position_ms":500}),
        json!({"command":"pause"}),
        json!({"command":"step_frames","frames":1}),
        json!({"command":"set_rate","rate":-1.0}),
    ] {
        run(preview.clone()).unwrap();
        run(cancel).unwrap();
        assert_eq!(engine.status().transport.preview_end_ms, None);
    }
    run(json!({"command":"set_transport_clock","external":false})).unwrap();
    run(json!({"command":"play_range","start_ms":1200,"end_ms":1201})).unwrap();
    thread::sleep(Duration::from_millis(10));
    let t = engine.status().transport;
    assert!(!t.playing);
    assert_eq!(t.position_ms, 1201);
    assert!(!engine.status().dirty);
}

#[test]
fn reverse_seek_only_stops_at_the_start() {
    let engine = Engine::new(small_project());
    engine
        .execute(Command::SetTransportClock { external: true })
        .unwrap();
    engine
        .execute(Command::Seek { position_ms: 2_000 })
        .unwrap();
    engine.execute(Command::SetRate { rate: -1.0 }).unwrap();
    engine.execute(Command::Play).unwrap();
    engine
        .execute(Command::Seek {
            position_ms: 10_000,
        })
        .unwrap();
    assert!(engine.status().transport.playing);
    engine.execute(Command::Seek { position_ms: 0 }).unwrap();
    assert!(!engine.status().transport.playing);
}

#[test]
fn search_keeps_later_word_times_after_a_normalized_token() {
    let mut project = small_project();
    let span = &mut project.transcript[0];
    span.words[0].text = "unmatched".into();
    let expected = span.words[1].start_ms;
    let engine = Engine::new(project);
    let hit = &engine
        .search("trusted", SearchSource::Transcript, 10, 0)
        .unwrap()
        .hits[0];
    assert_eq!(hit.word_index, Some(1));
    assert_eq!(hit.time_ms, expected);
    let earlier = &engine
        .search("I trusted", SearchSource::Transcript, 10, 0)
        .unwrap()
        .hits[0];
    assert_eq!(earlier.word_index, None);
}

#[test]
fn matching_after_a_missing_token_requires_a_word_boundary_and_limited_scan() {
    let mut span = TranscriptSpan {
        id: "a".into(),
        start_ms: 0,
        end_ms: 5000,
        text: "go cat".into(),
        words: ["go", "missing", "a", "cat"]
            .into_iter()
            .map(|text| Word {
                text: text.into(),
                start_ms: 0,
                end_ms: 1,
            })
            .collect(),
    };
    assert_eq!(matching_word(&span, &span.text, 4), Some(3));
    span.words.pop();
    assert_eq!(matching_word(&span, &span.text, 4), None);
    span.text = "x".repeat(50_000) + "target";
    span.words = vec![
        Word {
            text: "zz".into(),
            start_ms: 0,
            end_ms: 1
        };
        50_000
    ];
    assert_eq!(matching_word(&span, &span.text, 50_000), None);
}
