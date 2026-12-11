use super::source_table::SourceRow;
use super::*;
use rune::{ScrollSpec, text_input};

const TIME_COLUMN: f32 = 96.0;
const CHAT_COLORS: [&str; 4] = [CYAN, AMBER, "#a6b9ed", "#d9a0ac"];
pub(super) const SEARCH_PAGE: usize = 200;

/// The page of the shared `search` command that the panel shows.
#[derive(Default)]
pub(super) struct SearchPager {
    filter: &'static str,
    project_id: String,
    query: String,
    source_revision: u64,
    delay_ms: i64,
    error: Option<String>,
    /// The requested first hit. The page controls set it and `sync_search` clamps it.
    pub(super) offset: usize,
    /// The first hit of the page in `State::results`.
    pub(super) shown_offset: usize,
    pub(super) total: usize,
}

impl SearchPager {
    fn has_previous(&self) -> bool {
        self.shown_offset > 0
    }
    fn has_next(&self) -> bool {
        self.shown_offset.saturating_add(SEARCH_PAGE) < self.total
    }
    fn range(&self, shown: usize) -> String {
        if shown == 0 {
            format!("0 OF {}", self.total)
        } else {
            format!(
                "{}-{} OF {}",
                self.shown_offset + 1,
                self.shown_offset + shown,
                self.total
            )
        }
    }
}

/// Fetch the visible page again when the query, filter, project, source revision, chat
/// offset, or requested page changes. A new query, filter, or project starts at the first
/// page. Other changes keep the page and clamp it to the last page that still has hits.
pub(super) fn sync_search(s: &mut State, tx: &mut Tx) -> bool {
    let pager = &mut s.search_page;
    let new_scope = pager.filter != s.source_filter
        || pager.project_id != s.snapshot.project.id
        || pager.query != s.search.text;
    let moved = new_scope || pager.offset != pager.shown_offset;
    if !moved
        && pager.source_revision == s.snapshot.source_revision
        && pager.delay_ms == s.snapshot.settings.chat_delay_ms
    {
        return false;
    }
    if new_scope {
        s.last_follow_key.clear();
        pager.filter = s.source_filter;
        pager.project_id.clone_from(&s.snapshot.project.id);
        pager.query.clone_from(&s.search.text);
        pager.offset = 0;
    }
    pager.source_revision = s.snapshot.source_revision;
    pager.delay_ms = s.snapshot.settings.chat_delay_ms;
    pager.error = None;
    if s.search.text.trim().is_empty() {
        s.results.clear();
        pager.shown_offset = 0;
        pager.total = 0;
    } else {
        fetch_search_page(s);
    }
    if moved {
        tx.scroll_to_y("search-results", 0.0);
    }
    true
}

fn fetch_search_page(s: &mut State) {
    // A second request reads the last page when fewer hits remain than the requested offset.
    for _ in 0..2 {
        let request = json!({"command":"search", "query":s.search.text, "source":s.source_filter,
            "limit":SEARCH_PAGE, "offset":s.search_page.offset});
        let page = match s.engine.execute_json(request) {
            Ok(page) => page,
            Err(error) => {
                s.results.clear();
                s.search_page.offset = 0;
                s.search_page.total = 0;
                s.search_page.shown_offset = 0;
                s.search_page.error = Some(error.to_string());
                return;
            }
        };
        let total = page["total"]
            .as_u64()
            .and_then(|total| usize::try_from(total).ok())
            .unwrap_or(0);
        if total > 0 && s.search_page.offset >= total {
            s.search_page.offset = (total - 1) / SEARCH_PAGE * SEARCH_PAGE;
            continue;
        }
        if total == 0 {
            s.search_page.offset = 0;
        }
        s.search_page.total = total;
        s.search_page.shown_offset = s.search_page.offset;
        s.results = page
            .get("hits")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        return;
    }
}

fn page_button(key: &str, title: &str, a11y_label: &str, target: Option<usize>) -> El {
    let enabled = target.is_some();
    let mut control = el()
        .key(key)
        .role("button")
        .label(a11y_label)
        .focusable(enabled)
        .disabled(!enabled)
        .h(28.0)
        .px(10.0)
        .center_y()
        .radius(4.0)
        .fill(c(SURFACE))
        .border(1.0, c(LINE))
        .child(label(title, 11.0, if enabled { INK } else { MUTED }));
    if let Some(offset) = target {
        control = control
            .hover(c(INK).alpha(0.06))
            .press_scale(0.97)
            .on_press(move |s: &mut State| s.search_page.offset = offset);
    }
    control
}

fn search_pager(s: &State) -> El {
    let pager = &s.search_page;
    let page = pager.shown_offset / SEARCH_PAGE + 1;
    let pages = pager.total.div_ceil(SEARCH_PAGE);
    let status = format!("Page {page} of {pages}");
    row()
        .key("search-pager")
        .w_full()
        .h(34.0)
        .px(12.0)
        .gap(8.0)
        .center_y()
        .justify_between()
        .border_sides([1.0, 0.0, 0.0, 0.0], c(LINE))
        .child(page_button(
            "search-prev",
            "Previous",
            "Previous page of search results",
            pager
                .has_previous()
                .then(|| pager.shown_offset.saturating_sub(SEARCH_PAGE)),
        ))
        .child(
            label(status.clone(), 10.0, MUTED)
                .key("search-page-status")
                .role("status")
                .label(format!(
                    "{status}, results {}",
                    pager.range(s.results.len()).to_ascii_lowercase()
                ))
                .truncate()
                .min_w(0.0),
        )
        .child(page_button(
            "search-next",
            "Next",
            "Next page of search results",
            pager.has_next().then(|| pager.shown_offset + SEARCH_PAGE),
        ))
}

fn table_header(filter: &str) -> El {
    let mut header = row()
        .key("source-table-header")
        .w_full()
        .h(32.0)
        .fill(c(SURFACE))
        .border_sides([0.0, 0.0, 1.0, 0.0], c(LINE))
        .child(
            row()
                .key("source-time-header")
                .w(TIME_COLUMN)
                .h_full()
                .px(8.0)
                .center_y()
                .child(mono("TIME", 9.0, MUTED)),
        );
    if filter != "chat" {
        header = header.child(
            row()
                .key("source-transcript-header")
                .w(0.0)
                .grow(1.0)
                .min_w(0.0)
                .h_full()
                .px(10.0)
                .center_y()
                .child(label("TRANSCRIPT", 9.0, MUTED)),
        );
    }
    if filter != "transcript" {
        header = header.child(
            row()
                .key("source-chat-header")
                .w(0.0)
                .grow(1.0)
                .min_w(0.0)
                .h_full()
                .px(10.0)
                .center_y()
                .border_sides([0.0, 0.0, 0.0, 1.0], c(LINE))
                .child(label("CHAT", 9.0, MUTED)),
        );
    }
    header
}

fn transcript_column(s: &State, source_row: &SourceRow) -> El {
    let time = s.snapshot.transport.position_ms;
    let mut children = Vec::new();
    let mut words = Vec::new();
    let mut group_index = 0;
    for chunk in &source_row.transcript {
        let span = &s.snapshot.project.transcript[chunk.span_index];
        let active = span.start_ms <= time && time < span.end_ms;
        if span.words.is_empty() {
            if !words.is_empty() {
                children.push(
                    row()
                        .key(format!(
                            "source-words-{}-{group_index}",
                            source_row.bucket_ms
                        ))
                        .w_full()
                        .gap(3.0)
                        .flex_wrap()
                        .children(std::mem::take(&mut words)),
                );
                group_index += 1;
            }
            let at = span.start_ms;
            children.push(
                col().key(format!("span-{}", span.id)).w_full().child(
                    label(span.text.clone(), 12.0, if active { INK } else { MUTED })
                        .key(format!("span-text-{}", span.id))
                        .wrap_anywhere()
                        .w_full()
                        .on_press(State::seek_from_list(at)),
                ),
            );
            continue;
        }

        for word_index in chunk.word_start..chunk.word_end {
            let word = &span.words[word_index];
            let start = word.start_ms;
            let hot = start <= time && time < word.end_ms;
            words.push(
                label(
                    word.text.clone(),
                    12.0,
                    if hot {
                        BG
                    } else if active {
                        INK
                    } else {
                        MUTED
                    },
                )
                .key(format!("word-{}-{word_index}", span.id))
                .wrap_anywhere()
                .shrink()
                .min_w(0.0)
                .fill(if hot { c(CYAN) } else { Color::TRANSPARENT })
                .radius(2.0)
                .text_highlight(
                    rune::TextHighlight::new(0..word.text.len(), Color::TRANSPARENT)
                        .key(format!("word-highlight-{}-{word_index}", span.id)),
                )
                .on_press(State::seek_from_list(start)),
            );
        }
    }
    if !words.is_empty() {
        children.push(
            row()
                .key(format!(
                    "source-words-{}-{group_index}",
                    source_row.bucket_ms
                ))
                .w_full()
                .gap(3.0)
                .flex_wrap()
                .children(words),
        );
    }
    col()
        .key(format!("source-transcript-{}", source_row.bucket_ms))
        .w(0.0)
        .grow(1.0)
        .min_w(0.0)
        .px(10.0)
        .py(8.0)
        .gap(8.0)
        .children(children)
}

fn chat_column(s: &State, source_row: &SourceRow) -> El {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let time = s.snapshot.transport.position_ms;
    let mut column = col()
        .key(format!("source-chat-{}", source_row.bucket_ms))
        .w(0.0)
        .grow(1.0)
        .min_w(0.0)
        .px(10.0)
        .py(6.0)
        .gap(4.0)
        .border_sides([0.0, 0.0, 0.0, 1.0], c(LINE));
    for entry in &source_row.chat {
        let message = &s.snapshot.project.chat[entry.message_index];
        let at = entry.time_ms;
        let author = message.author_name.as_deref().unwrap_or(&message.author);
        let mut hash = DefaultHasher::new();
        message
            .author_id
            .as_deref()
            .unwrap_or(&message.author)
            .hash(&mut hash);
        let color = CHAT_COLORS[hash.finish() as usize % CHAT_COLORS.len()];
        let author_span = rune::Span::new(0, author.len()).bold().color(c(color));
        let ink = if time.abs_diff(at) < 1_800 {
            INK
        } else {
            "#aab5c3"
        };
        column = column.child(
            col()
                .key(format!("chat-{}", message.id))
                .w_full()
                .hover(c(INK).alpha(0.04))
                .on_press(State::seek_from_list(at))
                .child(
                    label(format!("{author}  {}", message.text), 11.0, ink)
                        .key(format!("chat-text-{}", message.id))
                        .spans([author_span])
                        .wrap_anywhere()
                        .w_full(),
                ),
        );
    }
    column
}

fn source_row(s: &State, index: usize) -> El {
    let index = s.source_table.row_index(s.source_filter, index);
    let source_row = &s.source_table.rows[index];
    let time = s.snapshot.transport.position_ms;
    let active = s.source_table.follow_row_index(time, s.source_filter) == Some(index);
    let at = match s.source_filter {
        "chat" => source_row.chat[0].time_ms,
        "transcript" => source_row.transcript[0].time_ms,
        _ => source_row.time_ms,
    };
    let mut line = row()
        .key(format!("source-row-{}", source_row.bucket_ms))
        .w_full()
        .min_h(34.0)
        .fill(c(if active { "#1b282c" } else { PANEL }))
        .border_sides(
            [0.0, 0.0, 1.0, if active { 2.0 } else { 0.0 }],
            c(if active { CYAN } else { LINE }),
        )
        .child(
            col()
                .key(format!("source-time-{}", source_row.bucket_ms))
                .w(TIME_COLUMN)
                .px(8.0)
                .py(8.0)
                .child(
                    mono(format_time(at), 9.0, if active { CYAN } else { MUTED })
                        .nowrap()
                        .w_full()
                        .on_press(State::seek_from_list(at)),
                ),
        );
    if s.source_filter != "chat" {
        line = line.child(transcript_column(s, source_row));
    }
    if s.source_filter != "transcript" {
        line = line.child(chat_column(s, source_row));
    }
    line
}

fn source_table(s: &State) -> El {
    let rows = col()
        .key("source-table-rows")
        .growth(rune::GrowthSpec::default())
        .w_full()
        .virtual_rows(
            s.source_table.count(s.source_filter),
            72.0,
            |s: &State, index| {
                let i = s.source_table.row_index(s.source_filter, index);
                format!("source-row-{}", s.source_table.rows[i].bucket_ms).into()
            },
            source_row,
        )
        .virtual_rows_version(s.source_table.generation.wrapping_mul(3).wrapping_add(
            match s.source_filter {
                "chat" => 1,
                "transcript" => 2,
                _ => 0,
            },
        ))
        .virtual_overscan(1.0, 0.5);
    col()
        .key("source-table")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .child(
            col()
                .key("source-table-content")
                .w_full()
                .child(rows)
                .on_wheel(|s: &mut State, _, _| {
                    if s.snapshot.settings.follow_playhead {
                        s.dispatch(json!({"command":"set_follow","enabled":false}));
                    }
                    false
                }),
        )
}

pub(super) fn panel(s: &State, width: f32, height: f32) -> El {
    let searching = !s.search.text.trim().is_empty();
    let search = text_input(&s.search, TextStyle::new(12.0, 450.0))
        .key("source-search")
        .role("searchbox")
        .label("Search chat and transcript")
        .placeholder(
            match s.source_filter {
                "transcript" => "Search transcript...",
                "chat" => "Search chat...",
                _ => "Search chat and transcript...",
            },
            c(MUTED),
        )
        .py(7.0)
        .single_line()
        .h(32.0)
        .w_full()
        .px(10.0)
        .fill(c(BG))
        .border(1.0, c(LINE))
        .radius(4.0)
        .on_edit(|s: &mut State| &mut s.search);
    let mut body = col()
        .key("source-panel")
        .w(width)
        .h(height)
        .min_h(0.0)
        .fill(c(PANEL))
        .border_sides([0.0, 1.0, 0.0, 0.0], c(LINE))
        .child(section("SOURCE TEXT", "CMD+F"))
        .child(
            col().px(12.0).pb(10.0).gap(8.0).child(search).child(
                row()
                    .w_full()
                    .flex_wrap()
                    .gap(6.0)
                    .child(button("filter-all", "All", s.source_filter == "all", |s| {
                        s.source_filter = "all"
                    }))
                    .child(button(
                        "filter-transcript",
                        "Transcript",
                        s.source_filter == "transcript",
                        |s| s.source_filter = "transcript",
                    ))
                    .child(button(
                        "filter-chat",
                        "Chat",
                        s.source_filter == "chat",
                        |s| s.source_filter = "chat",
                    ))
                    .child(el().grow(1.0))
                    .child(if searching {
                        button_tx("clear-search", "Clear", false, |s, tx| {
                            s.search = TextEdit::new("");
                            tx.focus(transport_keys::TIMELINE_FOCUS_KEY, false);
                        })
                    } else {
                        el()
                    }),
            ),
        )
        .child(divider());
    if searching {
        let mut results = col().key("search-results").w_full().gap(1.0);
        for (i, result) in s.results.iter().enumerate() {
            let source = result["source"].as_str().unwrap_or("text");
            let at = result
                .get("time_ms")
                .or_else(|| result.get("start_ms"))
                .or_else(|| result.get("position_ms"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            results = results.child(
                col()
                    .key(format!("result-{i}"))
                    .w_full()
                    .min_w(0.0)
                    .px(14.0)
                    .py(12.0)
                    .gap(8.0)
                    .hover(c(INK).alpha(0.04))
                    .on_press(State::seek_from_list(at))
                    .child(
                        row()
                            .w_full()
                            .gap(8.0)
                            .justify_between()
                            .child(
                                label(
                                    result["author"].as_str().map_or_else(
                                        || source.to_ascii_uppercase(),
                                        |author| {
                                            format!("{} / {author}", source.to_ascii_uppercase())
                                        },
                                    ),
                                    9.0,
                                    CYAN,
                                )
                                .truncate()
                                .grow(1.0)
                                .min_w(0.0),
                            )
                            .child(mono(format_time(at), 10.0, MUTED).nowrap()),
                    )
                    .child(
                        wrapped_label(result["text"].as_str().unwrap_or(""), 12.0, INK)
                            .key(format!("result-text-{i}")),
                    ),
            );
        }
        if s.results.is_empty() {
            let empty = match &s.search_page.error {
                Some(error) => wrapped_label(error, 12.0, "#f09b95").key("search-error"),
                None => wrapped_label("No matching text.", 12.0, MUTED),
            };
            results = results.child(empty.padding(16.0));
        }
        body = body
            .child(section(
                "SEARCH RESULTS",
                &s.search_page.range(s.results.len()),
            ))
            .child(results.scroll(ScrollSpec::default()).grow(1.0).min_h(0.0));
        if s.search_page.total > SEARCH_PAGE {
            body = body.child(search_pager(s));
        }
    } else {
        body = body.child(table_header(s.source_filter));
        if s.source_table.count(s.source_filter) == 0 {
            body = body.child(
                wrapped_label(
                    match s.source_filter {
                        "chat" => "Import replay chat to see messages.",
                        "transcript" => "Transcribe the source to see speech.",
                        _ => "Run transcription or import replay chat to see source text.",
                    },
                    12.0,
                    MUTED,
                )
                .padding(16.0)
                .grow(1.0),
            );
        } else {
            body = body.child(source_table(s));
        }
        body = body.child(
            row()
                .w_full()
                .h(34.0)
                .px(12.0)
                .gap(8.0)
                .center_y()
                .justify_between()
                .border_sides([1.0, 0.0, 0.0, 0.0], c(LINE))
                .child(
                    label(
                        if s.snapshot.settings.follow_playhead {
                            "Following playhead"
                        } else {
                            "Follow paused"
                        },
                        10.0,
                        MUTED,
                    )
                    .truncate()
                    .grow(1.0)
                    .min_w(0.0),
                )
                .child(button(
                    "follow",
                    if s.snapshot.settings.follow_playhead {
                        "Follow on"
                    } else {
                        "Resume"
                    },
                    s.snapshot.settings.follow_playhead,
                    State::toggle_follow,
                )),
        );
    }
    body
}
