use cliptit_core::{Snapshot, adjusted_chat_time};

pub(super) const SOURCE_BUCKET_MS: u64 = 1_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct TranscriptChunk {
    pub span_index: usize,
    pub word_start: usize,
    pub word_end: usize,
    bucket_ms: u64,
    pub time_ms: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ChatEntry {
    pub message_index: usize,
    pub time_ms: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ActiveWord {
    pub row_index: usize,
    pub span_index: usize,
    pub word_index: usize,
}

#[derive(Clone, Copy, Debug)]
struct WordInterval {
    word: ActiveWord,
    start_ms: u64,
    end_ms: u64,
}

#[derive(Debug, Default)]
struct ActiveWordIndex {
    intervals: Vec<WordInterval>,
    ends: Vec<u64>,
    tree_size: usize,
}

impl ActiveWordIndex {
    fn new(rows: &[SourceRow], project: &cliptit_core::Project) -> Self {
        let mut intervals = Vec::new();
        for (row_index, row) in rows.iter().enumerate() {
            for chunk in &row.transcript {
                let span = &project.transcript[chunk.span_index];
                for (word_index, word) in span
                    .words
                    .iter()
                    .enumerate()
                    .take(chunk.word_end)
                    .skip(chunk.word_start)
                {
                    intervals.push(WordInterval {
                        word: ActiveWord {
                            row_index,
                            span_index: chunk.span_index,
                            word_index,
                        },
                        start_ms: word.start_ms,
                        end_ms: word.end_ms,
                    });
                }
            }
        }
        intervals.sort_by_key(|interval| {
            (
                interval.start_ms,
                interval.end_ms,
                interval.word.row_index,
                interval.word.span_index,
                interval.word.word_index,
            )
        });
        if intervals.is_empty() {
            return Self::default();
        }
        let tree_size = intervals.len().next_power_of_two();
        let mut ends = vec![0; tree_size * 2];
        for (index, interval) in intervals.iter().enumerate() {
            ends[tree_size + index] = interval.end_ms;
        }
        for node in (1..tree_size).rev() {
            ends[node] = ends[node * 2].max(ends[node * 2 + 1]);
        }
        Self {
            intervals,
            ends,
            tree_size,
        }
    }

    fn active(&self, time_ms: u64) -> Option<ActiveWord> {
        if self.intervals.is_empty() {
            return None;
        }
        let query_end = self
            .intervals
            .partition_point(|interval| interval.start_ms <= time_ms);
        let index = self.rightmost_active(1, 0, self.tree_size, query_end, time_ms)?;
        Some(self.intervals[index].word)
    }

    /// Range-max search returns the latest-starting active interval in O(log n).
    fn rightmost_active(
        &self,
        node: usize,
        left: usize,
        right: usize,
        query_end: usize,
        time_ms: u64,
    ) -> Option<usize> {
        if left >= query_end || self.ends[node] <= time_ms {
            return None;
        }
        if right - left == 1 {
            return Some(left);
        }
        let middle = (left + right) / 2;
        self.rightmost_active(node * 2 + 1, middle, right, query_end, time_ms)
            .or_else(|| self.rightmost_active(node * 2, left, middle, query_end, time_ms))
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct SourceRow {
    pub bucket_ms: u64,
    pub time_ms: u64,
    pub transcript: Vec<TranscriptChunk>,
    pub chat: Vec<ChatEntry>,
}

impl SourceRow {
    fn new(bucket_ms: u64) -> Self {
        Self {
            bucket_ms,
            time_ms: u64::MAX,
            transcript: Vec::new(),
            chat: Vec::new(),
        }
    }
}

#[derive(Debug)]
pub(super) struct SourceTable {
    project_id: String,
    source_revision: u64,
    chat_delay_ms: i64,
    pub rows: Vec<SourceRow>,
    transcript_rows: Vec<usize>,
    chat_rows: Vec<usize>,
    active_words: ActiveWordIndex,
    pub generation: u64,
}

impl SourceTable {
    pub fn new(snapshot: &Snapshot) -> Self {
        let mut table = Self {
            project_id: String::new(),
            source_revision: u64::MAX,
            chat_delay_ms: i64::MIN,
            rows: Vec::new(),
            transcript_rows: Vec::new(),
            chat_rows: Vec::new(),
            active_words: ActiveWordIndex::default(),
            generation: 0,
        };
        table.sync(snapshot);
        table
    }

    /// Rebuild only when source identity, source contents, or chat alignment changes.
    /// Rows contain source indices and adjusted chat times, never copies of source items.
    pub fn sync(&mut self, snapshot: &Snapshot) -> bool {
        if self.project_id == snapshot.project.id
            && self.source_revision == snapshot.source_revision
            && self.chat_delay_ms == snapshot.settings.chat_delay_ms
        {
            return false;
        }
        self.project_id = snapshot.project.id.clone();
        self.source_revision = snapshot.source_revision;
        self.chat_delay_ms = snapshot.settings.chat_delay_ms;
        self.rows = build_rows(snapshot);
        self.transcript_rows.clear();
        self.chat_rows.clear();
        for (index, row) in self.rows.iter().enumerate() {
            if !row.transcript.is_empty() {
                self.transcript_rows.push(index);
            }
            if !row.chat.is_empty() {
                self.chat_rows.push(index);
            }
        }
        self.active_words = ActiveWordIndex::new(&self.rows, &snapshot.project);
        self.generation = self.generation.wrapping_add(1);
        true
    }

    fn filtered(&self, filter: &str) -> Option<&[usize]> {
        match filter {
            "chat" => Some(&self.chat_rows),
            "transcript" => Some(&self.transcript_rows),
            _ => None,
        }
    }

    pub fn count(&self, filter: &str) -> usize {
        self.filtered(filter)
            .map_or(self.rows.len(), <[usize]>::len)
    }

    pub fn row_index(&self, filter: &str, index: usize) -> usize {
        self.filtered(filter).map_or(index, |rows| rows[index])
    }

    /// Map the visible bucket to its original row, even in single-source views.
    pub fn follow_index(&self, time_ms: u64, filter: &str) -> Option<usize> {
        let bucket_ms = bucket(time_ms);
        if let Some(rows) = self.filtered(filter) {
            let end = rows.partition_point(|&i| self.rows[i].bucket_ms <= bucket_ms);
            return end.checked_sub(1).map(|i| rows[i]);
        }
        self.rows
            .partition_point(|row| row.bucket_ms <= bucket_ms)
            .checked_sub(1)
    }

    pub fn active_word(&self, time_ms: u64) -> Option<ActiveWord> {
        self.active_words.active(time_ms)
    }

    pub fn follow_row_index(&self, time_ms: u64, filter: &str) -> Option<usize> {
        if filter == "chat" {
            return self.follow_index(time_ms, filter);
        }
        self.active_word(time_ms)
            .map(|word| word.row_index)
            .or_else(|| self.follow_index(time_ms, filter))
    }
}

fn bucket(time_ms: u64) -> u64 {
    time_ms / SOURCE_BUCKET_MS * SOURCE_BUCKET_MS
}

fn transcript_chunks(snapshot: &Snapshot) -> Vec<TranscriptChunk> {
    let mut chunks = Vec::new();
    for (span_index, span) in snapshot.project.transcript.iter().enumerate() {
        if span.words.is_empty() {
            chunks.push(TranscriptChunk {
                span_index,
                word_start: 0,
                word_end: 0,
                bucket_ms: bucket(span.start_ms),
                time_ms: span.start_ms,
            });
            continue;
        }

        // Start with one entry per word so overlapping spans can interleave.
        // Adjacent entries coalesce below only when they are contiguous in the
        // same span, bucket, and global timestamp order.
        for (word_index, word) in span.words.iter().enumerate() {
            chunks.push(TranscriptChunk {
                span_index,
                word_start: word_index,
                word_end: word_index + 1,
                bucket_ms: bucket(word.start_ms),
                time_ms: word.start_ms,
            });
        }
    }
    chunks.sort_by_key(|chunk| {
        (
            chunk.bucket_ms,
            chunk.time_ms,
            chunk.span_index,
            chunk.word_start,
        )
    });
    let mut ordered: Vec<TranscriptChunk> = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        if let Some(previous) = ordered.last_mut()
            && previous.span_index == chunk.span_index
            && previous.bucket_ms == chunk.bucket_ms
            && previous.word_end == chunk.word_start
            && previous.word_start != previous.word_end
        {
            previous.word_end = chunk.word_end;
            continue;
        }
        ordered.push(chunk);
    }
    ordered
}

fn build_rows(snapshot: &Snapshot) -> Vec<SourceRow> {
    let project = &snapshot.project;
    let delay_ms = snapshot.settings.chat_delay_ms;
    let chunks = transcript_chunks(snapshot);
    let mut rows = Vec::new();
    let mut chunk_index = 0;
    let mut message_index = 0;

    // Project validation orders chat. A constant delay preserves that order,
    // including when several values clamp to the same source endpoint.
    while chunk_index < chunks.len() || message_index < project.chat.len() {
        let transcript_bucket = chunks.get(chunk_index).map(|chunk| chunk.bucket_ms);
        let chat_bucket = project.chat.get(message_index).map(|message| {
            bucket(adjusted_chat_time(
                message.time_ms,
                delay_ms,
                project.duration_ms,
            ))
        });
        let bucket_ms = match (transcript_bucket, chat_bucket) {
            (Some(transcript), Some(chat)) => transcript.min(chat),
            (Some(transcript), None) => transcript,
            (None, Some(chat)) => chat,
            (None, None) => break,
        };
        let mut row = SourceRow::new(bucket_ms);

        while let Some(chunk) = chunks.get(chunk_index).copied() {
            if chunk.bucket_ms != bucket_ms {
                break;
            }
            row.time_ms = row.time_ms.min(chunk.time_ms);
            row.transcript.push(chunk);
            chunk_index += 1;
        }
        while let Some(message) = project.chat.get(message_index) {
            let time_ms = adjusted_chat_time(message.time_ms, delay_ms, project.duration_ms);
            if bucket(time_ms) != bucket_ms {
                break;
            }
            row.time_ms = row.time_ms.min(time_ms);
            row.chat.push(ChatEntry {
                message_index,
                time_ms,
            });
            message_index += 1;
        }
        rows.push(row);
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use cliptit_core::{ChatMessage, Engine, Project, TranscriptSpan, Word};

    fn chat(id: &str, time_ms: u64) -> ChatMessage {
        ChatMessage {
            id: id.into(),
            author: "account".into(),
            author_id: None,
            author_name: Some("Display Name".into()),
            text: "aligned chat".into(),
            time_ms,
        }
    }

    fn snapshot() -> Snapshot {
        let project = Project {
            id: "source-table-test".into(),
            title: "Source table test".into(),
            duration_ms: 3_600_000,
            transcript: vec![
                TranscriptSpan {
                    id: "timed".into(),
                    start_ms: 10_100,
                    end_ms: 10_500,
                    text: "exact word".into(),
                    words: vec![Word {
                        text: "exact".into(),
                        start_ms: 10_125,
                        end_ms: 10_250,
                    }],
                },
                TranscriptSpan {
                    id: "fallback".into(),
                    start_ms: 200_000,
                    end_ms: 201_000,
                    text: "segment only".into(),
                    words: Vec::new(),
                },
            ],
            chat: vec![chat("chat", 10_400)],
            ..Project::default()
        };
        Engine::new(project).snapshot()
    }

    #[test]
    fn sparse_rows_share_one_second_buckets_and_follow_by_binary_search() {
        let snapshot = snapshot();
        let table = SourceTable::new(&snapshot);
        assert_eq!(table.rows.len(), 2, "no dense rows for empty hours");
        assert_eq!(table.rows[0].bucket_ms, 10_000);
        assert_eq!(table.rows[0].time_ms, 10_125);
        assert_eq!(table.rows[0].transcript.len(), 1);
        assert_eq!(table.rows[0].transcript[0].span_index, 0);
        assert_eq!(table.rows[0].transcript[0].word_start, 0);
        assert_eq!(table.rows[0].transcript[0].word_end, 1);
        assert_eq!(
            table.rows[0].chat,
            vec![ChatEntry {
                message_index: 0,
                time_ms: 10_400
            }]
        );
        assert_eq!(table.rows[1].bucket_ms, 200_000);
        assert_eq!(table.follow_index(0, "all"), None);
        assert_eq!(table.follow_index(10_000, "all"), Some(0));
        assert_eq!(table.follow_index(199_999, "all"), Some(0));
        assert_eq!(table.follow_index(200_000, "all"), Some(1));
    }

    #[test]
    fn long_span_words_align_with_later_chat_without_losing_words() {
        let mut snapshot = snapshot();
        snapshot.project.transcript = vec![TranscriptSpan {
            id: "long".into(),
            start_ms: 0,
            end_ms: 30_000,
            text: "thirty seconds".into(),
            words: (0..30)
                .map(|index| Word {
                    text: format!("word-{index}"),
                    start_ms: index * 1_000,
                    end_ms: index * 1_000 + 800,
                })
                .collect(),
        }];
        snapshot.project.chat = vec![chat("ten", 10_400)];
        let table = SourceTable::new(&snapshot);
        assert_eq!(table.rows.len(), 30);
        assert_eq!(
            table
                .rows
                .iter()
                .flat_map(|row| &row.transcript)
                .map(|chunk| chunk.word_end - chunk.word_start)
                .sum::<usize>(),
            30
        );
        let row = &table.rows[table.follow_index(10_500, "all").unwrap()];
        assert_eq!(row.bucket_ms, 10_000);
        assert_eq!(row.transcript.len(), 1);
        assert_eq!(
            (row.transcript[0].word_start, row.transcript[0].word_end),
            (10, 11)
        );
        assert_eq!(row.chat[0].time_ms, 10_400);
    }

    #[test]
    fn active_cross_second_word_overrides_the_later_chat_row() {
        let mut snapshot = snapshot();
        snapshot.project.transcript = vec![TranscriptSpan {
            id: "held".into(),
            start_ms: 9_000,
            end_ms: 12_000,
            text: "held".into(),
            words: vec![Word {
                text: "held".into(),
                start_ms: 9_900,
                end_ms: 11_200,
            }],
        }];
        snapshot.project.chat = vec![chat("later", 10_400)];
        let table = SourceTable::new(&snapshot);
        assert_eq!(table.follow_index(10_500, "all"), Some(1));
        let active = table.active_word(10_500).unwrap();
        assert_eq!(active.row_index, 0);
        assert_eq!(active.span_index, 0);
        assert_eq!(active.word_index, 0);
        assert_eq!(table.follow_row_index(10_500, "all"), Some(0));
        assert_eq!(table.active_word(11_200), None);
        assert_eq!(table.follow_row_index(11_200, "all"), Some(1));
    }

    #[test]
    fn overlapping_spans_keep_global_word_chronology() {
        let mut snapshot = snapshot();
        snapshot.project.chat.clear();
        snapshot.project.transcript = vec![
            TranscriptSpan {
                id: "a".into(),
                start_ms: 0,
                end_ms: 1_000,
                text: "a0 a1".into(),
                words: vec![
                    Word {
                        text: "a0".into(),
                        start_ms: 0,
                        end_ms: 90,
                    },
                    Word {
                        text: "a1".into(),
                        start_ms: 200,
                        end_ms: 290,
                    },
                ],
            },
            TranscriptSpan {
                id: "b".into(),
                start_ms: 50,
                end_ms: 900,
                text: "b0 b1".into(),
                words: vec![
                    Word {
                        text: "b0".into(),
                        start_ms: 100,
                        end_ms: 190,
                    },
                    Word {
                        text: "b1".into(),
                        start_ms: 300,
                        end_ms: 390,
                    },
                ],
            },
        ];
        let table = SourceTable::new(&snapshot);
        let words: Vec<(usize, usize)> = table.rows[0]
            .transcript
            .iter()
            .flat_map(|chunk| {
                (chunk.word_start..chunk.word_end).map(|word_index| (chunk.span_index, word_index))
            })
            .collect();
        assert_eq!(words, vec![(0, 0), (1, 0), (0, 1), (1, 1)]);
    }

    #[test]
    fn delay_and_project_identity_invalidate_the_cached_rows() {
        let mut snapshot = snapshot();
        let mut table = SourceTable::new(&snapshot);
        let generation = table.generation;
        assert!(!table.sync(&snapshot));

        snapshot.settings.chat_delay_ms = -1_500;
        assert!(table.sync(&snapshot));
        assert_eq!(table.rows[0].bucket_ms, 8_000);
        assert_eq!(table.rows[0].chat[0].time_ms, 8_900);
        assert_eq!(table.rows[1].bucket_ms, 10_000);
        assert!(table.generation > generation);

        snapshot.project.id = "replacement".into();
        snapshot.source_revision += 1;
        assert!(table.sync(&snapshot));
        assert_eq!(table.rows.len(), 3);
    }
}
