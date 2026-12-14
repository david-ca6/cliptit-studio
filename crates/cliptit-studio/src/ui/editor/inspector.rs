use super::*;

#[derive(Clone, Copy)]
enum Control {
    Track(usize),
    Effect(Parameter),
}

impl Control {
    fn name(self) -> &'static str {
        match self {
            Self::Track(_) => "track",
            Self::Effect(Parameter::Volume) => "volume",
            Self::Effect(Parameter::Zoom) => "zoom",
            Self::Effect(Parameter::CenterX) => "center-x",
            Self::Effect(Parameter::CenterY) => "center-y",
        }
    }
    fn range(self) -> (f32, f32) {
        if matches!(self, Self::Effect(Parameter::Zoom)) {
            (1.0, 4.0)
        } else {
            (0.0, 1.0)
        }
    }
    fn set(self, s: &mut State, value: f32) {
        self.set_at(s, value, None);
    }
    fn set_at(self, s: &mut State, value: f32, target: Option<&(String, u64)>) {
        let (lo, hi) = self.range();
        let value = (value.clamp(lo, hi) * 100.0).round() / 100.0;
        let action = match self {
            Self::Track(track) => Edit::SetTrack {
                track,
                volume: value,
            },
            Self::Effect(parameter) => {
                let Some(x) = selected(s) else { return };
                let id = x.id.clone();
                if x.keys(parameter).is_empty() {
                    Edit::SetValue {
                        id,
                        parameter,
                        value,
                    }
                } else if let Some(offset_ms) = match target {
                    Some((segment, at)) if segment == &id => Some(*at),
                    Some(_) => None,
                    None => offset(s, x),
                } {
                    Edit::SetKey {
                        id,
                        parameter,
                        offset_ms,
                        value,
                    }
                } else {
                    return;
                }
            }
        };
        apply(s, action);
    }
}
fn offset(s: &State, x: &Segment) -> Option<u64> {
    status(s)
        .position_ms
        .checked_sub(x.at_ms)
        .filter(|ms| *ms <= x.duration_ms())
}
fn slider(s: &State, control: Control, current: f32, width: f32, enabled: bool) -> El {
    let key = control.name();
    let (lo, hi) = control.range();
    let value = s
        .edit
        .slider
        .as_ref()
        .filter(|(id, _)| id == key)
        .map_or(current, |(_, v)| *v);
    let t = (value - lo) / (hi - lo);
    let w = width - 134.0;
    let color = if !enabled {
        MUTED
    } else if lo > 0.0 {
        AMBER
    } else {
        CYAN
    };
    let delta = if lo > 0.0 { 0.10 } else { 0.05 };
    let mut rail = el()
        .key(format!("adjust-{key}"))
        .w(w)
        .h(24.0)
        .role("slider")
        .label(key)
        .disabled(!enabled)
        .focusable(enabled)
        .range_value(value as f64, lo as f64, hi as f64)
        .child(
            el().absolute(0.0, 10.0)
                .w(w)
                .h(4.0)
                .radius(2.0)
                .fill(c(LINE)),
        )
        .child(
            el().absolute(0.0, 10.0)
                .w(w * t)
                .h(4.0)
                .radius(2.0)
                .fill(c(color).alpha(0.72)),
        )
        .child(
            el().absolute((w - 8.0) * t, 5.0)
                .size(8.0, 14.0)
                .radius(3.0)
                .fill(c(color)),
        );
    if enabled {
        let version = status(s).version;
        rail = rail
            .on_set_value(move |s: &mut State, v, _| control.set(s, v as f32))
            .on_step(move |s: &mut State, n, _| control.set(s, current + n as f32 * 0.01))
            .on_drag(move |s: &mut State, d: &mut Drag, tx| {
                if d.phase == Phase::Down && !d.cancelled() && status(s).version == version {
                    if status(s).playing {
                        command(s, Op::Pause);
                    }
                    s.edit.slider_target =
                        selected(s).and_then(|x| offset(s, x).map(|at| (x.id.clone(), at)));
                }
                if d.cancelled()
                    || s.snapshot
                        .editor
                        .as_ref()
                        .is_none_or(|e| e.version != version)
                {
                    s.edit.slider = None;
                    s.edit.slider_target = None;
                    return;
                }
                let v = lo + (d.x / d.w).clamp(0.0, 1.0) * (hi - lo);
                if d.phase == Phase::Up {
                    s.edit.slider = None;
                    let target = s.edit.slider_target.take();
                    control.set_at(s, v, target.as_ref());
                } else {
                    s.edit.slider = Some((key.to_owned(), v));
                }
                tx.instant();
            });
    }
    row()
        .w_full()
        .gap(6.0)
        .center_y()
        .child(
            action_button(
                format!("{key}-minus"),
                "-",
                false,
                enabled && current > lo,
                move |s| control.set(s, current - delta),
            )
            .w(22.0)
            .h(22.0)
            .px(7.0),
        )
        .child(rail)
        .child(
            action_button(
                format!("{key}-plus"),
                "+",
                false,
                enabled && current < hi,
                move |s| control.set(s, current + delta),
            )
            .w(22.0)
            .h(22.0)
            .px(7.0),
        )
        .child(mono(
            if lo > 0.0 {
                format!("{value:.2}x")
            } else {
                format!("{:.0}%", value * 100.0)
            },
            11.0,
            color,
        ))
}

fn effect(s: &State, x: &Segment, p: Parameter, width: f32) -> El {
    let control = Control::Effect(p);
    let name = control.name();
    let at = offset(s, x);
    let local = status(s)
        .position_ms
        .saturating_sub(x.at_ms)
        .min(x.duration_ms());
    let value = x.value(p, local);
    let envelope = x.keys(p);
    let keyed = at.is_some() && envelope.iter().any(|k| k.offset_ms == local);
    let previous = envelope
        .iter()
        .rev()
        .find(|k| x.at_ms + k.offset_ms < status(s).position_ms)
        .map(|k| x.at_ms + k.offset_ms);
    let next = envelope
        .iter()
        .find(|k| x.at_ms + k.offset_ms > status(s).position_ms)
        .map(|k| x.at_ms + k.offset_ms);
    let id = x.id.clone();
    let reset_id = id.clone();
    let animated = !envelope.is_empty();
    col()
        .w_full()
        .gap(4.0)
        .child(
            row()
                .w_full()
                .center_y()
                .justify_between()
                .child(label(
                    match p {
                        Parameter::Zoom => "Zoom",
                        Parameter::CenterX => "Center X",
                        Parameter::CenterY => "Center Y",
                        Parameter::Volume => "Segment volume",
                    },
                    12.0,
                    INK,
                ))
                .child(mono(
                    if animated {
                        format!("{} KEYS", envelope.len())
                    } else {
                        "CONSTANT".into()
                    },
                    9.0,
                    MUTED,
                )),
        )
        .child(slider(s, control, value, width, !animated || at.is_some()))
        .child(
            row()
                .w_full()
                .gap(4.0)
                .child(
                    action_button(
                        format!("{name}-previous"),
                        "<",
                        false,
                        previous.is_some(),
                        move |s| seek(s, previous.unwrap()),
                    )
                    .px(8.0)
                    .h(23.0)
                    .label("Previous keyframe"),
                )
                .child(
                    action_button(
                        format!("key-{name}"),
                        if keyed { "Remove key" } else { "+ Keyframe" },
                        keyed,
                        at.is_some(),
                        move |s| {
                            // Playback can advance without rebuilding this button.
                            let Some(segment) = selected(s).filter(|x| x.id == id) else {
                                return;
                            };
                            let Some(local) = offset(s, segment) else {
                                return;
                            };
                            let value = segment.value(p, local);
                            let keyed = segment.keys(p).iter().any(|k| k.offset_ms == local);
                            let id = id.clone();
                            let action = if keyed {
                                Edit::RemoveKey {
                                    id,
                                    parameter: p,
                                    offset_ms: local,
                                }
                            } else {
                                Edit::SetKey {
                                    id,
                                    parameter: p,
                                    offset_ms: local,
                                    value,
                                }
                            };
                            apply(s, action);
                        },
                    )
                    .px(8.0)
                    .h(23.0),
                )
                .child(
                    action_button(
                        format!("{name}-next"),
                        ">",
                        false,
                        next.is_some(),
                        move |s| seek(s, next.unwrap()),
                    )
                    .px(8.0)
                    .h(23.0)
                    .label("Next keyframe"),
                )
                .child(el().grow(1.0))
                .child(
                    button(format!("{name}-reset"), "Reset", false, move |s| {
                        apply(
                            s,
                            Edit::SetValue {
                                id: reset_id.clone(),
                                parameter: p,
                                value: if matches!(p, Parameter::CenterX | Parameter::CenterY) {
                                    0.5
                                } else {
                                    1.0
                                },
                            },
                        );
                    })
                    .px(8.0)
                    .h(23.0)
                    .help("Clear all keys for this control and restore the default"),
                ),
        )
}
pub(super) fn view(s: &State, width: f32, height: f32) -> El {
    let track = s.edit.track;
    let mut body = col()
        .w_full()
        .min_h(0.0)
        .grow(1.0)
        .px(14.0)
        .py(10.0)
        .gap(10.0)
        .scroll(rune::ScrollSpec::default())
        .child(label(format!("Track {} volume", track + 1), 12.0, INK))
        .child(slider(
            s,
            Control::Track(track),
            sequence(s).levels[track],
            width,
            true,
        ))
        .child(divider());
    if let Some(x) = selected(s) {
        let start = x.at_ms;
        let end = start + x.duration_ms();
        body = body
            .child(
                row()
                    .center_y()
                    .w_full()
                    .justify_between()
                    .child(mono("SEGMENT", 10.0, MUTED))
                    .child(mono(format_time(x.duration_ms()), 11.0, CYAN)),
            )
            .child(mono(
                format!("VOD  {}", markers::time_text(x.start_ms, x.end_ms)),
                10.0,
                MUTED,
            ))
            .child(
                row()
                    .gap(6.0)
                    .child(
                        button("segment-start", "Go to start", false, move |s| {
                            seek(s, start)
                        })
                        .h(23.0),
                    )
                    .child(
                        button("segment-end", "Go to end", false, move |s| seek(s, end)).h(23.0),
                    ),
            )
            .child(divider())
            .child(effect(s, x, Parameter::Zoom, width))
            .child(divider())
            .child(effect(s, x, Parameter::CenterX, width))
            .child(divider())
            .child(effect(s, x, Parameter::CenterY, width))
            .child(divider())
            .child(effect(s, x, Parameter::Volume, width))
            .child(wrapped_label(
                if offset(s, x).is_none() {
                    "Move the playhead inside this segment to edit keyframes."
                } else {
                    "Add a keyframe, then move the playhead and adjust the slider to animate."
                },
                11.0,
                MUTED,
            ));
    } else {
        body=body.child(wrapped_label("Select a segment to adjust zoom and audio. Use Source clips to add footage to this track.",12.0,MUTED));
    }
    col()
        .w(width)
        .h(height)
        .fill(c(PANEL))
        .border_sides([0.0, 0.0, 0.0, 1.0], c(LINE))
        .child(section("INSPECTOR", &format!("T{}", track + 1)))
        .child(divider())
        .child(body)
}
