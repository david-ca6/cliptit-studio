use super::*;
use cliptit_core::SUBTITLE_FONTS;

fn change(s: &mut State, update: impl FnOnce(&mut SubtitleStyle)) {
    let mut style = sequence(s).subtitles.style.clone();
    update(&mut style);
    edit(s, Action::SetStyle { style });
}

#[derive(Clone, Copy)]
pub(super) enum Layer {
    Fill,
    Inner,
    Outer,
    Shadow,
}
impl Layer {
    pub(super) fn title(self) -> &'static str {
        match self {
            Self::Fill => "Text color",
            Self::Inner => "Inner outline",
            Self::Outer => "Outer outline",
            Self::Shadow => "Shadow",
        }
    }
    pub(super) fn color(self, style: &SubtitleStyle) -> &str {
        match self {
            Self::Fill => &style.fill,
            Self::Inner => &style.inner_color,
            Self::Outer => &style.outer_color,
            Self::Shadow => &style.shadow_color,
        }
    }
    pub(super) fn color_mut(self, style: &mut SubtitleStyle) -> &mut String {
        match self {
            Self::Fill => &mut style.fill,
            Self::Inner => &mut style.inner_color,
            Self::Outer => &mut style.outer_color,
            Self::Shadow => &mut style.shadow_color,
        }
    }
}

pub(super) fn palette(current: &str) -> El {
    row().w_full().flex_wrap().gap(8.).children(
        [
            "#FFFFFF", "#000000", "#252537", "#FFE100", "#FF9E43", "#FF5858", "#FF84C1", "#BB98FF",
            "#6989D7", "#5EDCFF", "#71DED5", "#9AFF7A",
        ]
        .into_iter()
        .enumerate()
        .map(|(i, color)| {
            let chosen = current.eq_ignore_ascii_case(color);
            el().key(format!("cc-swatch-{i}"))
                .size(36., 32.)
                .radius(5.)
                .role("button")
                .focusable(true)
                .label(color)
                .fill(c(color))
                .border(
                    if chosen { 3. } else { 1. },
                    c(if chosen { CYAN } else { LINE }),
                )
                .on_press(move |s: &mut State| {
                    if let Some(draft) = &mut s.edit.captions.draft {
                        draft.input = TextEdit::new(color);
                    }
                })
        }),
    )
}

fn stepper(
    key: &'static str,
    value: u16,
    step: u16,
    min: u16,
    max: u16,
    unit: &str,
    set: fn(&mut SubtitleStyle, u16),
) -> El {
    row()
        .center_y()
        .gap(3.)
        .child(
            action_button(
                format!("cc-{key}-minus"),
                "-",
                false,
                value > min,
                move |s| change(s, |v| set(v, value.saturating_sub(step).max(min))),
            )
            .size(25., 24.)
            .px(8.),
        )
        .child(mono(format!("{value}{unit}"), 11., INK).w(43.).pl(5.))
        .child(
            action_button(
                format!("cc-{key}-plus"),
                "+",
                false,
                value < max,
                move |s| change(s, |v| set(v, (value + step).min(max))),
            )
            .size(25., 24.)
            .px(8.),
        )
}
fn paint(style: &SubtitleStyle, key: &'static str, layer: Layer, control: El) -> El {
    let hex = layer.color(style);
    row()
        .w_full()
        .center_y()
        .gap(8.)
        .child(
            button_tx(format!("cc-{key}-color"), "", false, move |s, tx| {
                open(s, Field::Color(layer), tx)
            })
            .size(27., 24.)
            .px(0.)
            .fill(c(hex))
            .border(1., c(MUTED))
            .help(hex)
            .label(layer.title()),
        )
        .child(label(layer.title(), 12., INK).grow(1.))
        .child(control)
}

pub(in crate::ui::editor) fn inspector(s: &State, width: f32, height: f32) -> El {
    let style = &sequence(s).subtitles.style;
    let mut body = col().w_full().px(13.).py(10.).gap(9.);
    if let Some(cue) = selected(s) {
        let mut details = col()
            .key("cue-details")
            .w_full()
            .gap(8.)
            .child(
                row()
                    .w_full()
                    .center_y()
                    .justify_between()
                    .child(mono(
                        markers::time_text(cue.start_ms, cue.end_ms),
                        10.,
                        AMBER,
                    ))
                    .child(
                        button_tx("cc-edit-cue", "Edit text", false, |s, tx| {
                            open(s, Field::Text, tx)
                        })
                        .h(24.),
                    ),
            )
            .child(wrapped_label(&cue.text, 14., INK));
        if cue.words.len() > 1 {
            details =
                details
                    .child(label("Split after a word", 11., MUTED))
                    .child(
                        row().w_full().flex_wrap().gap(4.).children(
                            cue.words.iter().take(cue.words.len() - 1).enumerate().map(
                                |(i, word)| {
                                    button(format!("cc-word-{i}"), &word.text, false, move |s| {
                                        split_after(s, i + 1)
                                    })
                                    .help(format!("Split after {}", word.text))
                                    .h(23.)
                                    .px(7.)
                                    .max_w(width - 28.)
                                },
                            ),
                        ),
                    );
        }
        body = body.child(details.child(divider()));
    }
    body = body
        .child(mono("STYLE   /   ALL SUBTITLES", 10., MUTED))
        .child(
            row()
                .w_full()
                .gap(6.)
                .child(
                    button(
                        "cc-comic",
                        "Comic gold",
                        style == &SubtitleStyle::comic(),
                        |s| change(s, |v| *v = SubtitleStyle::comic()),
                    )
                    .grow(1.)
                    .center(),
                )
                .child(
                    button(
                        "cc-blue",
                        "Blue pop",
                        style == &SubtitleStyle::blue(),
                        |s| change(s, |v| *v = SubtitleStyle::blue()),
                    )
                    .grow(1.)
                    .center(),
                ),
        )
        .child(
            row()
                .w_full()
                .gap(4.)
                .children(SUBTITLE_FONTS.iter().enumerate().map(|(i, &font)| {
                    button(format!("cc-font-{i}"), font, style.font == font, move |s| {
                        change(s, |v| v.font = font.into())
                    })
                    .px(6.)
                    .grow(1.)
                    .center()
                })),
        )
        .child(
            row()
                .w_full()
                .center_y()
                .gap(7.)
                .child(
                    button("cc-uppercase", "ABC", style.uppercase, |s| {
                        change(s, |v| v.uppercase = !v.uppercase)
                    })
                    .help("Use uppercase")
                    .h(24.),
                )
                .child(label("Size", 12., INK).grow(1.))
                .child(stepper("size", style.size, 4, 24, 180, "px", |v, n| {
                    v.size = n
                })),
        )
        .child(paint(
            style,
            "fill",
            Layer::Fill,
            mono(&style.fill, 11., MUTED),
        ))
        .child(paint(
            style,
            "inner",
            Layer::Inner,
            stepper("inner", style.inner_px.into(), 1, 0, 24, "px", |v, n| {
                v.inner_px = n as u8
            }),
        ))
        .child(paint(
            style,
            "outer",
            Layer::Outer,
            stepper("outer", style.outer_px.into(), 1, 0, 24, "px", |v, n| {
                v.outer_px = n as u8
            }),
        ))
        .child(paint(
            style,
            "shadow",
            Layer::Shadow,
            stepper("shadow", style.shadow_px.into(), 1, 0, 30, "px", |v, n| {
                v.shadow_px = n as u8
            }),
        ))
        .child(
            row()
                .w_full()
                .center_y()
                .justify_between()
                .child(label("Bottom margin", 12., INK))
                .child(stepper(
                    "bottom",
                    style.bottom.into(),
                    1,
                    0,
                    80,
                    "%",
                    |v, n| v.bottom = n as u8,
                )),
        );
    col()
        .w(width)
        .h(height)
        .fill(c(PANEL))
        .border_sides([0., 0., 0., 1.], c(LINE))
        .child(section("SUBTITLE INSPECTOR", "CC"))
        .child(
            col()
                .w_full()
                .grow(1.)
                .min_h(0.)
                .key("cc-inspector")
                .scroll(rune::ScrollSpec::default())
                .child(body),
        )
}
