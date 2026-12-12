use super::*;
use cliptit_core::{SUBTITLE_FONTS, SubtitlePreset};

const SEARCH: &str = "cc-search";
const LIST: &str = "cc-options";

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Font,
    Preset,
}

impl Kind {
    fn key(self) -> &'static str {
        match self {
            Self::Font => "cc-font",
            Self::Preset => "cc-preset",
        }
    }
    fn title(self) -> &'static str {
        match self {
            Self::Font => "Font",
            Self::Preset => "Preset",
        }
    }
}

pub(in crate::ui::editor) struct Picker {
    kind: Kind,
    search: TextEdit,
    names: Vec<String>,
    matches: Vec<usize>,
    cursor: usize,
}

fn presets(s: &State) -> impl Iterator<Item = &SubtitlePreset> {
    static BUILTINS: std::sync::LazyLock<[SubtitlePreset; 2]> =
        std::sync::LazyLock::new(SubtitlePreset::builtins);
    BUILTINS
        .iter()
        .chain(s.snapshot.settings.subtitle_presets.iter())
}

fn current(s: &State) -> &str {
    let style = &sequence(s).subtitles.style;
    let last = s.edit.captions.preset.as_deref();
    presets(s)
        .filter(|p| &p.style == style)
        .min_by_key(|p| Some(p.name.as_str()) != last)
        .map_or("Custom", |p| &p.name)
}

fn show_picker(s: &mut State, kind: Kind, tx: &mut Tx) {
    let (names, selected): (Vec<String>, &str) = match kind {
        Kind::Font => (
            SUBTITLE_FONTS
                .into_iter()
                .map(String::from)
                .chain(caption_fonts::installed().iter().map(|f| f.name.clone()))
                .collect(),
            caption_fonts::canonical_name(&sequence(s).subtitles.style.font).unwrap_or_default(),
        ),
        Kind::Preset => (presets(s).map(|p| p.name.clone()).collect(), current(s)),
    };
    let cursor = names.iter().position(|n| n == selected).unwrap_or_default();
    s.edit.captions.picker = Some(Picker {
        kind,
        search: TextEdit::default(),
        matches: (0..names.len()).collect(),
        names,
        cursor,
    });
    tx.focus(SEARCH, true);
    tx.scroll_center_in_instant(LIST, format!("cc-option-{cursor}"));
}

fn select_option(s: &mut State, index: usize) {
    let Some(picker) = s.edit.captions.picker.as_ref() else {
        return;
    };
    let Some(&id) = picker.matches.get(index) else {
        return;
    };
    let name = picker.names[id].clone();
    let kind = picker.kind;
    s.edit.captions.picker = None;
    let style = match kind {
        Kind::Font if name.eq_ignore_ascii_case(&sequence(s).subtitles.style.font) => return,
        Kind::Font => SubtitleStyle {
            font: name,
            ..sequence(s).subtitles.style.clone()
        },
        Kind::Preset => {
            let Some(style) = presets(s).find(|p| p.name == name).map(|p| p.style.clone()) else {
                return;
            };
            s.edit.captions.preset = Some(name);
            style
        }
    };
    if style != sequence(s).subtitles.style {
        edit(s, Action::SetStyle { style });
    }
}

fn trigger(s: &State, kind: Kind, value: &str) -> El {
    button_tx(kind.key(), value, false, move |s, tx| {
        show_picker(s, kind, tx)
    })
    .label(format!("{}: {value}", kind.title()))
    .has_popup(rune::HasPopup::Listbox)
    .expanded(
        s.edit
            .captions
            .picker
            .as_ref()
            .is_some_and(|p| p.kind == kind),
    )
    .help(value)
    .grow(1.)
    .shrink()
    .pr(24.)
    .child(
        el().pin(None, Some(11.), Some(9.), None)
            .size(8., 5.)
            .shape(Shape::new().triangles([[0., 0.], [8., 0.], [4., 5.]], [c(MUTED); 3])),
    )
}

pub(super) fn controls(s: &State) -> El {
    let font = &sequence(s).subtitles.style.font;
    let family = caption_fonts::canonical_name(font);
    let mut controls = col()
        .w_full()
        .gap(9.)
        .child(
            row()
                .w_full()
                .center_y()
                .gap(6.)
                .child(label("Preset", 12., INK).w(40.))
                .child(trigger(s, Kind::Preset, current(s)))
                .child(
                    button_tx("cc-save-preset", "Save preset", false, |s, tx| {
                        open(s, Field::Preset, tx)
                    })
                    .label("Save new preset")
                    .help("Save the current subtitle style as a new preset"),
                ),
        )
        .child(
            row()
                .w_full()
                .center_y()
                .gap(6.)
                .child(label("Font", 12., INK).w(40.))
                .child(trigger(s, Kind::Font, family.unwrap_or(font))),
        );
    if family.is_none() {
        controls = controls.child(label(
            "Font unavailable. Preview uses IBM Plex Sans.",
            11.,
            AMBER,
        ));
    }
    controls
}

fn option(s: &State, index: usize) -> El {
    let picker = s.edit.captions.picker.as_ref().unwrap();
    let name = &picker.names[picker.matches[index]];
    button(
        format!("cc-option-{index}"),
        name,
        picker.cursor == index,
        move |s| select_option(s, index),
    )
    .w_full()
    .role("option")
    .a11y_selected(picker.cursor == index)
    .help_when_truncated(name)
}

pub(in crate::ui::editor) fn dropdown(s: &State) -> Option<El> {
    let picker = s.edit.captions.picker.as_ref()?;
    let count = picker.matches.len();
    let prompt = format!("Search {}s", picker.kind.title().to_lowercase());
    let search = rune::text_input(&picker.search, TextStyle::new(13., 450.))
        .key(SEARCH)
        .label(&prompt)
        .single_line()
        .w_full()
        .h(30.)
        .px(8.)
        .py(7.)
        .fill(c(BG))
        .radius(4.)
        .placeholder(prompt, c(MUTED))
        .on_edit_opt(|s: &mut State| s.edit.captions.picker.as_mut().map(|p| &mut p.search))
        .on_input_change(|s: &mut State, tx| {
            let Some(p) = s.edit.captions.picker.as_mut() else {
                return;
            };
            let query = p.search.text.trim().to_lowercase();
            p.matches = (0..p.names.len())
                .filter(|&i| p.names[i].to_lowercase().contains(&query))
                .collect();
            p.cursor = 0;
            tx.scroll_to_instant(LIST, 0., 0.);
        })
        .on_input_key(|s: &mut State, event, tx| {
            let Some(p) = s.edit.captions.picker.as_mut() else {
                return false;
            };
            match event.key {
                Key::Up => p.cursor = p.cursor.saturating_sub(1),
                Key::Down => p.cursor = (p.cursor + 1).min(p.matches.len().saturating_sub(1)),
                _ => return false,
            }
            tx.scroll_center_unless_visible_in_instant(LIST, format!("cc-option-{}", p.cursor));
            true
        })
        .on_submit(|s: &mut State, _| {
            if let Some(p) = &s.edit.captions.picker {
                select_option(s, p.cursor);
            }
        });
    let list = if count == 0 {
        label("No matches", 12., MUTED).h(28.).pl(8.)
    } else {
        col()
            .key(LIST)
            .w_full()
            .shrink()
            .min_h(0.)
            .h(count.min(8) as f32 * 28.)
            .scroll(rune::ScrollSpec::default())
            .child(
                col()
                    .w_full()
                    .key("cc-option-rows")
                    .growth(rune::GrowthSpec::default())
                    .virtual_rows(
                        count,
                        28.,
                        |_: &State, i| format!("cc-option-{i}").into(),
                        option,
                    ),
            )
    };
    Some(
        col()
            .key("cc-dropdown")
            .role("listbox")
            .label(picker.kind.title())
            .anchored_fit(
                picker.kind.key(),
                rune::Side::Bottom,
                rune::Align::Start,
                4.,
            )
            .modal(true, |s: &mut State| s.edit.captions.picker = None)
            .focus_return(picker.kind.key())
            .w(236.)
            .px(6.)
            .py(6.)
            .gap(5.)
            .fill(c(PANEL))
            .border(1., c(LINE))
            .radius(6.)
            .child(search)
            .child(list),
    )
}
