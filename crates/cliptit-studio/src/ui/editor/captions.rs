//! Selection, text drafts and grouping controls are local. Committed changes
//! always go through the sequence version and shared editor history.
use super::*;
use cliptit_core::{SubtitleAction as Action, SubtitleCue, SubtitleStyle};

mod picker;
mod style;
pub(super) use picker::dropdown;
pub(super) use style::inspector;

#[derive(Default)]
pub(super) struct Panel {
    pub(super) open: bool,
    pub(super) selected: Option<usize>,
    selected_id: Option<String>,
    pub(super) drag: Option<lanes::CueDrag>,
    pub(super) boundary: Option<lanes::BoundaryDrag>,
    inline: TextEdit,
    editing: Option<(String, u64)>,
    // A pointer press can blur the input before its drag callback runs.
    pub(super) inline_from: Option<u64>,
    keep_punctuation: bool,
    track: usize,
    length: usize,
    pause: usize,
    replace: bool,
    followed: Option<usize>,
    draft: Option<Draft>,
    pub(super) picker: Option<picker::Picker>,
    preset: Option<String>,
}
const WORDS: [usize; 5] = [7, 10, 14, 1, 4];
const PAUSES: [u64; 3] = [500, 800, 300];

impl Panel {
    pub(super) fn reconcile(&mut self, seq: &Sequence, at: u64) {
        self.picker = None;
        self.drag = None;
        self.boundary = None;
        self.inline_from = None;
        self.replace = false;
        let cues = &seq.subtitles.cues;
        if cues.is_empty() {
            self.editing = None;
        }
        self.followed = None;
        let index = self
            .selected_id
            .as_ref()
            .and_then(|id| cues.iter().position(|c| &c.id == id))
            .or_else(|| nearest(cues, at));
        self.choose(cues, index);
    }

    fn choose(&mut self, cues: &[SubtitleCue], index: Option<usize>) {
        if self.editing.is_none()
            && let Some(i) = index
            && (self.selected_id.as_ref() != Some(&cues[i].id) || self.inline.text != cues[i].text)
        {
            self.inline = TextEdit::new(&cues[i].text);
        }
        self.selected = index;
        self.selected_id = index.map(|i| cues[i].id.clone());
    }
}

pub(super) fn choose(s: &mut State, index: Option<usize>) {
    s.edit
        .captions
        .choose(&s.snapshot.sequence.as_ref().unwrap().subtitles.cues, index);
}

fn sample(s: &State) -> u64 {
    let e = status(s);
    edit_player::sample_ms(e.position_ms, e.duration_ms, e.playing, e.rate)
}

pub(in crate::ui) fn close(s: &mut State) {
    s.edit.captions.draft = None;
    s.dialog = None;
    s.error = None;
}
fn nearest(cues: &[SubtitleCue], at: u64) -> Option<usize> {
    let last = cues.len().checked_sub(1)?;
    Some(cues.partition_point(|c| c.end_ms <= at).min(last))
}
fn cues(s: &State) -> &[SubtitleCue] {
    &sequence(s).subtitles.cues
}
fn selected(s: &State) -> Option<&SubtitleCue> {
    cues(s).get(s.edit.captions.selected?)
}

// Keep the inspector and the visible line together when the user scrubs.
// Never switch the target under a pointer drag or a modal draft.
pub(in crate::ui) fn follow(s: &mut State, tx: &mut Tx) -> bool {
    let panel = &s.edit.captions;
    if !panel.open {
        s.edit.captions.followed = None;
        return false;
    }
    if panel.drag.is_some()
        || panel.boundary.is_some()
        || panel.editing.is_some()
        || panel.picker.is_some()
        || s.dialog.is_some()
    {
        return false;
    }
    let at = sample(s);
    let list = cues(s);
    let current = nearest(list, at).filter(|&i| (list[i].start_ms..list[i].end_ms).contains(&at));
    if panel.followed == current {
        return false;
    }
    s.edit.captions.followed = current;
    let Some(i) = current else { return false };
    tx.scroll_center_unless_visible_in_instant("cc-list", format!("cc-row-{}", cues(s)[i].id));
    let changed = s.edit.captions.selected != Some(i);
    choose(s, Some(i));
    changed
}

pub(super) fn show(s: &mut State) {
    if !s.edit.captions.open {
        s.edit.captions.track = s.edit.track;
        choose(s, nearest(cues(s), sample(s)));
    }
    s.edit.captions.open = true;
}

pub(super) fn select(s: &mut State, i: usize) {
    let Some(cue) = cues(s).get(i) else { return };
    let at = cue.start_ms;
    s.edit.captions.open = true;
    choose(s, Some(i));
    seek(s, at);
}
pub(super) fn edit(s: &mut State, action: Action) -> bool {
    command(s, Op::Subtitles { action })
}

pub(super) const INLINE: &str = "cc-inline";

fn reset_inline(s: &mut State) {
    s.edit.captions.editing = None;
    s.edit.captions.inline =
        selected(s).map_or_else(TextEdit::default, |cue| TextEdit::new(&cue.text));
}

pub(super) fn finish_inline(s: &mut State) -> bool {
    let Some((id, version)) = s.edit.captions.editing.as_ref() else {
        return true;
    };
    if status(s).version != *version || selected(s).is_none_or(|cue| cue.id != *id) {
        s.error = Some("The sequence changed. Reload the subtitle before editing it.".into());
        return false;
    }
    let from = *version;
    let cue = selected(s).unwrap();
    let text = s.edit.captions.inline.text.trim();
    if text != cue.text
        && !edit(
            s,
            Action::Update {
                id: id.clone(),
                text: text.into(),
                start_ms: cue.start_ms,
                end_ms: cue.end_ms,
            },
        )
    {
        return false;
    }
    if status(s).version != from {
        s.edit.captions.inline_from = Some(from);
    }
    reset_inline(s);
    true
}

fn inline_input(s: &State) -> El {
    let p = &s.edit.captions;
    rune::text_input(&p.inline, TextStyle::new(14., 450.))
        .key(INLINE)
        .label("Subtitle text")
        .help("Enter applies changes. Shift+Enter inserts a line break. Esc cancels.")
        .w_full()
        .h(64.)
        .px(8.)
        .py(6.)
        .wrap_anywhere()
        .clip_soft(4.)
        .fill(c(BG))
        .border(1., c(if p.editing.is_some() { CYAN } else { LINE }))
        .on_edit(|s: &mut State| &mut s.edit.captions.inline)
        .on_focus_change(|s: &mut State, focused, _| {
            if s.snapshot.editor.is_none() {
                return;
            }
            if focused {
                if status(s).playing {
                    command(s, Op::Pause);
                }
                if let Some(cue) = selected(s) {
                    s.edit.captions.editing = Some((cue.id.clone(), status(s).version));
                }
            } else if !finish_inline(s) {
                // A blurred field may be about to unmount. Never bind a
                // rejected draft to a different selection or version.
                reset_inline(s);
            }
        })
        .on_input_key(|s: &mut State, event, tx| {
            if matches!(event.key, Key::Escape) {
                reset_inline(s);
                s.error = None;
                tx.focus(FOCUS, false);
                return true;
            }
            false
        })
        .on_submit(|s: &mut State, tx| {
            if finish_inline(s) {
                tx.focus(FOCUS, false);
            }
        })
}

pub(super) fn retime(s: &mut State, start_ms: u64, end_ms: u64) {
    let Some(cue) = selected(s) else { return };
    let action = Action::Update {
        id: cue.id.clone(),
        text: cue.text.clone(),
        start_ms,
        end_ms,
    };
    if edit(s, action) {
        seek(s, start_ms);
    }
}

fn generate(s: &mut State) {
    let p = &mut s.edit.captions;
    if !p.replace && !sequence(s).subtitles.cues.is_empty() {
        s.edit.captions.replace = true;
        return;
    }
    let p = &s.edit.captions;
    let action = Action::Generate {
        track: p.track,
        max_words: WORDS[p.length],
        pause_ms: PAUSES[p.pause],
        keep_punctuation: p.keep_punctuation,
    };
    if edit(s, action)
        && let Some(i) = nearest(cues(s), status(s).position_ms)
    {
        select(s, i);
    }
}
fn merge(s: &mut State, next: bool) {
    let (Some(cue), Some(i)) = (selected(s), s.edit.captions.selected) else {
        return;
    };
    let id = cue.id.clone();
    if edit(s, Action::Merge { id, next }) {
        select(s, if next { i } else { i.saturating_sub(1) });
    }
}
fn split_after(s: &mut State, after_word: usize) {
    let (Some(cue), Some(i)) = (selected(s), s.edit.captions.selected) else {
        return;
    };
    let id = cue.id.clone();
    if edit(s, Action::Split { id, after_word }) {
        select(s, i + 1);
    }
}
pub(super) fn split(s: &mut State) {
    let Some(cue) = selected(s) else { return };
    let at = status(s).position_ms;
    if !(cue.start_ms..cue.end_ms).contains(&at) || cue.words.len() < 2 {
        s.edit.notice =
            Some("Move the playhead inside a selected subtitle with at least two words.");
        return;
    }
    if let Some(n) = (1..cue.words.len()).min_by_key(|&i| cue.words[i].start_ms.abs_diff(at)) {
        split_after(s, n);
    }
}
pub(super) fn remove(s: &mut State) {
    if let Some(cue) = selected(s) {
        edit(s, Action::Delete { id: cue.id.clone() });
    }
}

pub(super) fn program(s: &State, width: f32, height: f32) -> El {
    let track = &sequence(s).subtitles;
    let picture = s.program.view(width, height);
    if track.cues.is_empty() {
        return picture;
    }
    let [x, y, w, h] = s.program.picture_bounds(width, height);
    let e = status(s);
    let idx = if e.rate >= 0. {
        Some(track.cues.partition_point(|c| c.start_ms <= e.position_ms))
    } else {
        track
            .cues
            .partition_point(|c| c.end_ms <= e.position_ms)
            .checked_sub(1)
    };
    let next = idx.and_then(|i| track.cues.get(i)).map(|c| c.text.as_str());
    caption_preview::prepare(next, &track.style, w, h);
    let Some(cue) = track.active(sample(s)) else {
        return picture;
    };
    let overlay = caption_preview::view(&cue.text, &track.style, w, h)
        .absolute(x, y)
        .frame_motion(rune::Anim::INSTANT);
    picture.child(overlay)
}

fn cue_row(s: &State, i: usize) -> El {
    let Some(cue) = cues(s).get(i) else {
        return el();
    };
    let chosen = s.edit.captions.selected == Some(i);
    let id = cue.id.clone();
    let text = &cue.text;
    col()
        .w_full()
        .h(60.)
        .px(12.)
        .py(7.)
        .gap(3.)
        .clip_soft(0.)
        .fill(c(if chosen { "#302a20" } else { PANEL }))
        .border_sides(
            [0., 0., 1., if chosen { 2. } else { 0. }],
            c(if chosen { AMBER } else { LINE }),
        )
        .role("button")
        .label(text.clone())
        .focusable(true)
        .hover(c(INK).alpha(0.05))
        .help(text.clone())
        .on_press(move |s: &mut State, tx: &mut Tx| {
            if cues(s).get(i).is_some_and(|cue| cue.id == id) {
                select(s, i);
                tx.focus(FOCUS, false);
            }
        })
        .child(mono(
            markers::time_text(cue.start_ms, cue.end_ms),
            10.,
            if chosen { AMBER } else { MUTED },
        ))
        .child(wrapped_label(text, 12., INK))
}

pub(super) fn list(s: &State, width: f32, height: f32) -> El {
    let p = &s.edit.captions;
    let count = cues(s).len();
    let controls = col()
        .w_full()
        .px(12.)
        .py(9.)
        .gap(7.)
        .child(
            row()
                .w_full()
                .center_y()
                .gap(5.)
                .child(label("Dialogue", 11., MUTED).grow(1.))
                .children((0..TRACKS).map(|i| {
                    button(
                        format!("cc-track-{i}"),
                        &format!("T{}", i + 1),
                        p.track == i,
                        move |s| s.edit.captions.track = i,
                    )
                    .h(24.)
                })),
        )
        .child(
            row()
                .w_full()
                .gap(5.)
                .child(
                    button(
                        "cc-length",
                        &if WORDS[p.length] == 1 {
                            "One word".into()
                        } else {
                            format!("{} words max", WORDS[p.length])
                        },
                        false,
                        |s| {
                            let v = &mut s.edit.captions.length;
                            *v = (*v + 1) % WORDS.len();
                        },
                    )
                    .grow(1.)
                    .help("Cycle the maximum words per subtitle"),
                )
                .child(
                    button(
                        "cc-pause",
                        &format!("{} ms gap", PAUSES[p.pause]),
                        false,
                        |s| {
                            let v = &mut s.edit.captions.pause;
                            *v = (*v + 1) % PAUSES.len();
                        },
                    )
                    .grow(1.)
                    .help("Cycle the pause that starts a new subtitle"),
                ),
        )
        .child(row().w_full().center_y().gap(5.)
            .child(label("Commas & periods", 11., MUTED).grow(1.))
            .child(button("cc-punctuation", if p.keep_punctuation { "Keep" } else { "Remove" },
                p.keep_punctuation, |s| {
                    let keep = &mut s.edit.captions.keep_punctuation;
                    *keep = !*keep;
                }).h(24.).help("Split at commas and periods. Click to keep or remove them in generated subtitles.")))
        .child(if p.replace {
            row()
                .w_full()
                .gap(6.)
                .child(button("cc-replace", "Replace all", true, generate).grow(1.))
                .child(button("cc-keep", "Cancel", false, |s| {
                    s.edit.captions.replace = false
                }))
        } else {
            action_button(
                "cc-generate",
                if count == 0 {
                    "Generate from transcript"
                } else {
                    "Regenerate from transcript"
                },
                true,
                !s.snapshot.project.transcript.is_empty(),
                generate,
            )
            .w_full()
            .center()
        });
    let body = if count == 0 {
        col().w_full().px(14.).py(18.).child(wrapped_label(if s.snapshot.project.transcript.is_empty(){
            "Transcribe the source first, or add a subtitle at the playhead."
        }else{
            "Split at commas, periods and pauses. Click a word to cut before it, or drag a divider to move the split."
        },12.,MUTED))
    } else {
        col()
            .key("cc-list")
            .w_full()
            .min_h(0.)
            .grow(1.)
            .scroll(rune::ScrollSpec::default())
            .child(
                col()
                    .w_full()
                    .key("cc-rows")
                    .growth(rune::GrowthSpec::default())
                    .virtual_rows(
                        count,
                        60.,
                        |s: &State, i| format!("cc-row-{}", cues(s)[i].id).into(),
                        cue_row,
                    )
                    .virtual_rows_version(
                        status(s)
                            .version
                            .wrapping_mul(65537)
                            .wrapping_add(p.selected.unwrap_or_default() as u64),
                    )
                    .virtual_overscan(1., 0.5),
            )
    };
    col()
        .w(width)
        .h(height)
        .fill(c(PANEL))
        .border_sides([0., 1., 0., 0.], c(LINE))
        .child(section("SUBTITLES", &format!("{count:02}")))
        .child(controls)
        .child(divider())
        .child(body)
}

pub(super) fn tools(s: &State) -> El {
    let selected = selected(s);
    let i = s.edit.captions.selected.unwrap_or_default();
    let can_split = selected.is_some_and(|c| c.words.len() > 1);
    row()
        .center_y()
        .gap(6.)
        .child(button_tx("cc-add", "+ Add", true, |s, tx| {
            open(s, Field::New, tx)
        }))
        .child(action_button_tx(
            "cc-edit",
            "Edit text",
            false,
            selected.is_some(),
            |s, tx| {
                let input = &mut s.edit.captions.inline;
                input.anchor = 0;
                input.focus = input.text.len();
                tx.focus(INLINE, true);
            },
        ))
        .child(action_button(
            "cc-prev",
            "Merge previous",
            false,
            i > 0,
            |s| merge(s, false),
        ))
        .child(action_button(
            "cc-next",
            "Merge next",
            false,
            i + 1 < cues(s).len(),
            |s| merge(s, true),
        ))
        .child(action_button(
            "cc-split", "Split  S", false, can_split, split,
        ))
        .child(action_button(
            "cc-delete",
            "Delete",
            false,
            selected.is_some(),
            remove,
        ))
}

#[derive(Clone, Copy)]
enum Field {
    New,
    Preset,
    Color(style::Layer),
}
struct Draft {
    version: u64,
    field: Field,
    input: TextEdit,
    start: u64,
    end: u64,
}
fn open(s: &mut State, field: Field, tx: &mut Tx) {
    if status(s).playing {
        command(s, Op::Pause);
    }
    let e = status(s);
    let (start, end, value) = match field {
        Field::New => {
            let start = e.position_ms;
            let end = cues(s)
                .iter()
                .find(|c| c.end_ms > start)
                .map_or(e.duration_ms, |c| c.start_ms)
                .min(start + 2000);
            if end <= start {
                s.error = Some("Move the playhead to an empty part of the subtitle lane.".into());
                return;
            }
            (start, end, "")
        }
        Field::Preset => (0, 0, ""),
        Field::Color(layer) => (0, 0, layer.color(&sequence(s).subtitles.style)),
    };
    let mut input = TextEdit::new(value);
    input.anchor = 0;
    s.edit.captions.draft = Some(Draft {
        version: e.version,
        field,
        input,
        start,
        end,
    });
    s.dialog = Some(Dialog::Subtitle);
    s.error = None;
    tx.focus("cc-input", true);
}
fn commit(s: &mut State) {
    let Some(d) = s.edit.captions.draft.as_ref() else {
        return;
    };
    if s.snapshot.editor.as_ref().map(|e| e.version) != Some(d.version) {
        s.error = Some("The sequence changed. Close this draft and try again.".into());
        return;
    }
    let text = d.input.text.trim().to_owned();
    let start_ms = d.start;
    let end_ms = d.end;
    let action = match d.field {
        Field::Preset => {
            let style = &sequence(s).subtitles.style;
            if s.try_dispatch(json!({"command":"save_subtitle_preset","name":text,"style":style})) {
                s.edit.captions.preset = Some(text);
                close(s);
            }
            return;
        }
        Field::New => Action::Add {
            start_ms,
            end_ms,
            text,
        },
        Field::Color(layer) => {
            let mut style = sequence(s).subtitles.style.clone();
            *layer.color_mut(&mut style) = text;
            Action::SetStyle { style }
        }
    };
    if edit(s, action) {
        s.dialog = None;
        s.edit.captions.draft = None;
        if end_ms > 0
            && let Some(i) = nearest(cues(s), start_ms)
        {
            select(s, i);
        }
    }
}
pub(in crate::ui) fn title(s: &State) -> &'static str {
    match s.edit.captions.draft.as_ref().map(|d| d.field) {
        Some(Field::New) => "Add subtitle",
        Some(Field::Preset) => "Save new preset",
        Some(Field::Color(layer)) => layer.title(),
        _ => "Edit subtitle",
    }
}
pub(in crate::ui) fn dialog(s: &State) -> (El, El) {
    let Some(d) = &s.edit.captions.draft else {
        return (col(), row());
    };
    let input = rune::text_input(&d.input, TextStyle::new(15., 450.))
        .key("cc-input")
        .label(title(s))
        .single_line()
        .w_full()
        .h(42.)
        .px(10.)
        .fill(c(BG))
        .radius(4.)
        .border(1., c(LINE))
        .on_edit(|s: &mut State| &mut s.edit.captions.draft.as_mut().unwrap().input)
        .on_submit(|s: &mut State, _| commit(s));
    let mut body = col().w_full().gap(12.);
    if let Field::Color(_) = d.field {
        body = body
            .child(label("Choose a color or enter #RRGGBB", 12., MUTED))
            .child(style::palette(&d.input.text));
    } else if matches!(d.field, Field::Preset) {
        body = body.child(label(
            "Name this style to use it in any project.",
            12.,
            MUTED,
        ));
    } else {
        body = body.child(mono(markers::time_text(d.start, d.end), 12., AMBER));
    }
    (
        body.child(input),
        row()
            .w_full()
            .justify_end()
            .gap(8.)
            .child(button("cc-cancel", "Cancel", false, close))
            .child(button(
                "cc-apply",
                if matches!(d.field, Field::Preset) {
                    "Save preset"
                } else {
                    "Apply"
                },
                true,
                commit,
            )),
    )
}
