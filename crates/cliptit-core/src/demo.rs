use crate::{
    ChatMessage, ClassificationBand, Marker, Project, Provenance, TranscriptSpan, WaveformPeak,
    Word,
};

/// All content, timestamps, waveform values, and class scores here are synthetic.
pub(crate) fn project() -> Project {
    let mut project = Project {
        id: "demo-clockwork-castle-v1".into(),
        title: "Clockwork Castle - SYNTHETIC DEMO".into(),
        duration_ms: 720_000,
        is_demo: true,
        transcript_provenance: Some(Provenance {
            model_id: "synthetic-demo-no-model-inference".into(),
            runtime: "built-in demo".into(),
            timestamp_granularity: "synthetic word timestamps".into(),
            ..Provenance::default()
        }),
        classifications_provenance: Some(Provenance {
            model_id: "synthetic-demo-no-model-inference".into(),
            runtime: "built-in demo".into(),
            ..Provenance::default()
        }),
        ..Project::default()
    };
    type TimedDemoWords<'a> = (u64, &'a [(&'a str, u64, u64)]);
    let passages: &[TimedDemoWords<'_>] = &[
        (
            12_000,
            &[
                ("Welcome", 0, 500),
                ("back", 540, 800),
                ("to", 850, 990),
                ("Clockwork", 1040, 1500),
                ("Castle.", 1540, 2100),
            ],
        ),
        (
            47_000,
            &[
                ("The", 0, 150),
                ("bridge", 180, 550),
                ("is", 600, 780),
                ("probably", 830, 1270),
                ("safe.", 1350, 1900),
            ],
        ),
        (
            92_000,
            &[
                ("Chat,", 0, 350),
                ("please", 400, 690),
                ("remember", 740, 1200),
                ("that", 1250, 1470),
                ("I", 1510, 1610),
                ("am", 1640, 1800),
                ("a", 1840, 1910),
                ("professional.", 1960, 2690),
            ],
        ),
        (
            151_000,
            &[
                ("We", 0, 170),
                ("need", 210, 460),
                ("one", 520, 800),
                ("more", 850, 1140),
                ("key", 1190, 1510),
                ("for", 1560, 1770),
                ("the", 1820, 1930),
                ("tower.", 1990, 2480),
            ],
        ),
        (
            223_000,
            &[
                ("Why", 0, 300),
                ("is", 340, 500),
                ("that", 540, 740),
                ("little", 780, 1050),
                ("duck", 1110, 1460),
                ("following", 1520, 2010),
                ("me?", 2070, 2410),
            ],
        ),
        (
            303_000,
            &[
                ("There", 0, 250),
                ("is", 290, 450),
                ("no", 510, 820),
                ("way", 880, 1220),
                ("the", 1290, 1430),
                ("duck", 1490, 1830),
                ("is", 1890, 2060),
                ("the", 2120, 2250),
                ("final", 2310, 2680),
                ("boss.", 2750, 3200),
            ],
        ),
        (
            331_000,
            &[
                ("Okay,", 0, 420),
                ("one", 500, 810),
                ("careful", 880, 1360),
                ("jump.", 1430, 1880),
            ],
        ),
        (
            337_400,
            &[
                ("I", 0, 110),
                ("can", 150, 320),
                ("make", 370, 620),
                ("this.", 680, 1070),
            ],
        ),
        (
            340_200,
            &[
                ("Wait,", 0, 420),
                ("the", 500, 650),
                ("duck", 700, 1050),
                ("has", 1110, 1310),
                ("a", 1360, 1440),
                ("health", 1500, 1830),
                ("bar!", 1900, 2380),
            ],
        ),
        (
            344_000,
            &[
                ("It", 0, 170),
                ("was", 220, 420),
                ("the", 480, 620),
                ("final", 680, 1010),
                ("boss", 1070, 1450),
                ("all", 1510, 1740),
                ("along!", 1800, 2270),
            ],
        ),
        (
            349_000,
            &[
                ("I", 0, 100),
                ("trusted", 170, 650),
                ("that", 720, 960),
                ("duck.", 1020, 1450),
            ],
        ),
        (
            361_000,
            &[
                ("Somebody", 0, 500),
                ("please", 560, 850),
                ("clip", 910, 1220),
                ("that.", 1280, 1630),
            ],
        ),
        (
            421_000,
            &[
                ("The", 0, 150),
                ("rematch", 200, 700),
                ("starts", 760, 1110),
                ("now.", 1180, 1550),
            ],
        ),
        (
            517_000,
            &[
                ("This", 0, 280),
                ("time", 340, 650),
                ("we", 710, 850),
                ("have", 910, 1140),
                ("a", 1190, 1260),
                ("plan.", 1330, 1770),
            ],
        ),
        (
            601_000,
            &[
                ("Victory", 0, 650),
                ("for", 710, 950),
                ("the", 1010, 1170),
                ("castle!", 1230, 1860),
            ],
        ),
        (
            698_000,
            &[
                ("Thanks", 0, 340),
                ("for", 400, 610),
                ("watching.", 670, 1290),
                ("See", 1450, 1700),
                ("you", 1760, 1960),
                ("next", 2020, 2290),
                ("time.", 2350, 2710),
            ],
        ),
    ];
    for (index, (start, words)) in passages.iter().enumerate() {
        let words: Vec<Word> = words
            .iter()
            .map(|(text, a, b)| Word {
                text: (*text).into(),
                start_ms: start + a,
                end_ms: start + b,
            })
            .collect();
        project.transcript.push(TranscriptSpan {
            id: format!("demo-span-{index}"),
            start_ms: *start,
            end_ms: words.last().unwrap().end_ms,
            text: words
                .iter()
                .map(|word| word.text.as_str())
                .collect::<Vec<_>>()
                .join(" "),
            words,
        });
    }
    let authors = [
        "Mochi", "Gearbox", "Luna", "Toast", "Pixel", "Rin", "Nori", "Cloud", "Taro", "Skye",
        "Bean", "Nova",
    ];
    let quiet = [
        "hello hello",
        "the castle looks amazing",
        "nice jump",
        "duck friend",
        "take the left path",
        "you got this",
    ];
    for index in 0..110 {
        let time_ms = 5_000 + index as u64 * 6_300;
        let author = authors[index % authors.len()];
        project.chat.push(ChatMessage {
            id: format!("demo-chat-{index}"),
            author: author.into(),
            author_id: Some(format!("demo-author-{}", index % authors.len())),
            author_name: Some(author.into()),
            text: quiet[index % quiet.len()].into(),
            time_ms,
        });
    }
    let reactions = [
        "THE DUCK HAS A HEALTH BAR",
        "I KNEW IT",
        "QUACK ATTACK",
        "clip it",
        "betrayal arc",
        "LOOOL",
        "the real final boss",
        "never trust a duck",
        "that timing",
        "professional gamer",
        "the health bar reveal",
        "I trusted that duck too",
    ];
    for index in 0..82 {
        let time_ms = 340_500 + index as u64 * 290;
        let author = authors[(index * 5 + 3) % authors.len()];
        project.chat.push(ChatMessage {
            id: format!("demo-reaction-{index}"),
            author: author.into(),
            author_id: Some(format!("demo-author-{}", (index * 5 + 3) % authors.len())),
            author_name: Some(author.into()),
            text: reactions[index % reactions.len()].into(),
            time_ms,
        });
    }
    project.chat.sort_by_key(|message| message.time_ms);
    for index in 0..1_440 {
        let start_ms = index * 500;
        let pulse = ((index as f64 * 0.47).sin().abs() * 0.22
            + (index as f64 * 0.113).cos().abs() * 0.1) as f32;
        let event = if (338_000..365_000).contains(&start_ms) {
            0.43
        } else if (600_000..608_000).contains(&start_ms) {
            0.23
        } else {
            0.0
        };
        let amplitude = (0.06 + pulse + event).min(0.96);
        project.waveform.push(WaveformPeak {
            start_ms,
            end_ms: start_ms + 500,
            min: -amplitude * 0.88,
            max: amplitude,
            rms: amplitude * 0.43,
        });
    }
    for (index, (start, end, class_name, confidence)) in [
        (0, 720_000, "Music", 0.55),
        (12_000, 15_000, "Speech", 0.92),
        (337_000, 350_000, "Speech", 0.94),
        (342_000, 358_000, "Laughter", 0.88),
        (600_000, 610_000, "Cheering", 0.78),
    ]
    .into_iter()
    .enumerate()
    {
        project.classifications.push(ClassificationBand {
            id: format!("demo-class-{index}"),
            start_ms: start,
            end_ms: end,
            class_name: format!("{class_name} (demo)"),
            confidence,
            class_id: None,
        });
    }
    project.markers.push(Marker {
        id: "demo-marker-duck".into(),
        start_ms: 337_400,
        end_ms: 363_000,
        label: "Duck boss reveal - demo".into(),
        color: None,
    });
    project.markers.push(Marker {
        id: "demo-marker-laugh".into(),
        start_ms: 352_000,
        end_ms: 352_000,
        label: "Laugh peak - demo".into(),
        color: Some("#71DED5".into()),
    });
    project
}
