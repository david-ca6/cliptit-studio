//! Marker editor: a small modal for marker text and color. New markers start at
//! the playhead (or the pending in point). Enter saves through core commands.

use super::*;
use rune::text_input;

/// Text field focus key inside the marker editor.
pub(super) const MARKER_INPUT_KEY: &str = "marker-label-input";

/// Marker colors offered by the editor. `None` is the default amber.
pub(super) const MARKER_COLORS: [(Option<&str>, &str); 7] = [
    (None, "Default"),
    (Some("#F07167"), "Red"),
    (Some("#F4A261"), "Orange"),
    (Some("#7BD389"), "Green"),
    (Some("#71DED5"), "Cyan"),
    (Some("#6FA8FF"), "Blue"),
    (Some("#C39BFF"), "Purple"),
];

/// The marker being created (`id: None`) or edited.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct MarkerDraft {
    pub(super) project_generation: u64,
    pub(super) editor_version: Option<u64>,
    pub(super) selection_revision: Option<u64>,
    pub(super) id: Option<String>,
    pub(super) start_ms: u64,
    pub(super) end_ms: u64,
    pub(super) color: Option<String>,
}

/// Display color of a marker. Uncolored markers use amber.
pub(super) fn marker_color(marker: &cliptit_core::Marker) -> Color {
    color_or_default(marker.color.as_deref())
}

pub(super) fn color_or_default(color: Option<&str>) -> Color {
    color.and_then(rune::color::hex).unwrap_or_else(|| c(AMBER))
}

/// Label to show for a marker. Empty labels show the marker kind.
pub(super) fn display_label(marker: &cliptit_core::Marker) -> String {
    if !marker.label.trim().is_empty() {
        marker.label.clone()
    } else if marker.is_point() {
        "Bookmark".into()
    } else {
        format!("Clip at {}", format_time(marker.start_ms))
    }
}

/// Source time text: one timestamp for a point, `start - end` for a range.
pub(super) fn time_text(start_ms: u64, end_ms: u64) -> String {
    if start_ms == end_ms {
        format_time(start_ms)
    } else {
        format!("{} - {}", format_time(start_ms), format_time(end_ms))
    }
}

/// Open the editor for a new marker at the playhead. A pending in point makes
/// it a range from the in point to the playhead.
pub(super) fn open_new(s: &mut State, tx: &mut Tx) {
    if s.snapshot.project.duration_ms == 0 {
        s.notice = "Load a source before adding markers".into();
        return;
    }
    let (now, pending, editor_version) = match &s.snapshot.editor {
        Some(e) => (e.position_ms, e.pending_in_ms, Some(e.version)),
        None => (
            s.snapshot
                .transport
                .position_ms
                .min(s.snapshot.project.duration_ms),
            s.snapshot.pending_in_ms,
            None,
        ),
    };
    let (start_ms, end_ms) = match pending {
        Some(start) => (start.min(now), start.max(now)),
        None => (now, now),
    };
    open(
        s,
        MarkerDraft {
            project_generation: s.snapshot.project_generation,
            editor_version,
            selection_revision: s
                .snapshot
                .editor
                .as_ref()
                .map(|e| e.selection_revision)
                .or_else(|| pending.map(|_| s.snapshot.in_revision)),
            id: None,
            start_ms,
            end_ms,
            color: None,
        },
        "",
        tx,
    );
}

/// Open the editor for an existing marker.
pub(super) fn open_edit(s: &mut State, id: &str, tx: &mut Tx) {
    let Some(marker) = s.snapshot.project.markers.iter().find(|m| m.id == id) else {
        return;
    };
    let draft = MarkerDraft {
        project_generation: s.snapshot.project_generation,
        editor_version: None,
        selection_revision: None,
        id: Some(marker.id.clone()),
        start_ms: marker.start_ms,
        end_ms: marker.end_ms,
        color: marker.color.clone(),
    };
    let label = marker.label.clone();
    open(s, draft, &label, tx);
}

fn open(s: &mut State, draft: MarkerDraft, label: &str, tx: &mut Tx) {
    s.marker_text = TextEdit::new(label);
    s.marker_draft = Some(draft);
    s.dialog = Some(Dialog::Marker);
    s.error = None;
    tx.focus(MARKER_INPUT_KEY, false);
}

pub(super) fn close(s: &mut State) {
    s.marker_draft = None;
    if s.dialog == Some(Dialog::Marker) {
        s.dialog = None;
    }
}

/// Save the draft through `add_marker` or `update_marker`.
pub(super) fn commit(s: &mut State) {
    let Some(draft) = s.marker_draft.clone() else {
        return;
    };
    if let Some(version) = draft.editor_version {
        if s.try_dispatch(json!({"command":"editor","expected_version":version,
            "action":{"op":"save_moment","selection_revision":draft.selection_revision,"start_ms":draft.start_ms,"end_ms":draft.end_ms,
            "label":s.marker_text.text.trim(),"color":draft.color}}))
        {
            s.edit.notice = Some(if draft.start_ms == draft.end_ms {
                "Added a source bookmark"
            } else {
                "Added selection to Moments"
            });
            close(s);
        }
        return;
    }
    let unchanged_label = draft.id.as_ref().is_some_and(|id| {
        s.snapshot
            .project
            .markers
            .iter()
            .any(|marker| marker.id == *id && marker.label == s.marker_text.text)
    });
    let label = s.marker_text.text.trim().to_owned();
    let mut command = match &draft.id {
        None => json!({
            "command": "add_marker",
            "consume_in_revision":draft.selection_revision,
            "expected_generation": draft.project_generation,
            "start_ms": draft.start_ms,
            "end_ms": draft.end_ms,
            "label": label,
            "color": draft.color,
        }),
        Some(id) => json!({
            "command": "update_marker",
            "expected_generation": draft.project_generation,
            "id": id,
            "label": label,
            "color": draft.color,
        }),
    };
    // An unchanged legacy label must not be revalidated as new input.
    if unchanged_label && let Some(fields) = command.as_object_mut() {
        fields.remove("label");
    }
    if s.try_dispatch(command) {
        s.notice = if draft.id.is_some() {
            "Marker updated".into()
        } else {
            format!(
                "Marker added at {}",
                time_text(draft.start_ms, draft.end_ms)
            )
        };
        close(s);
    }
}

fn delete(s: &mut State) {
    let Some(draft) = s.marker_draft.as_ref() else {
        return;
    };
    let Some(id) = draft.id.clone() else {
        return;
    };
    request_delete(s, &id, draft.project_generation);
}

pub(super) fn request_delete(s: &mut State, id: &str, generation: u64) {
    if s.snapshot.project_generation == generation && s.snapshot.project.sequences.contains_key(id)
    {
        close(s);
        s.confirm = Some(Confirm::DeleteClip {
            id: id.to_owned(),
            revision: s.snapshot.project_revision,
        });
        return;
    }
    if s.try_dispatch(json!({"command":"delete_marker","id":id,"expected_generation":generation})) {
        s.notice = "Marker deleted".into();
        close(s);
    }
}

fn swatch(index: usize, color: Option<&'static str>, name: &str, selected: bool) -> El {
    el().key(format!("marker-color-{index}"))
        .role("radio")
        .label(format!("{name} marker color"))
        .focusable(true)
        .size(26.0, 26.0)
        .radius(13.0)
        .fill(color_or_default(color))
        .border(
            if selected { 2.0 } else { 1.0 },
            c(if selected { INK } else { LINE }),
        )
        .hover(c(INK).alpha(0.12))
        .on_press(move |s: &mut State| {
            if let Some(draft) = s.marker_draft.as_mut() {
                draft.color = color.map(str::to_owned);
            }
        })
}

/// Body and footer of the marker editor dialog.
pub(super) fn editor(s: &State) -> (El, El) {
    let Some(draft) = &s.marker_draft else {
        return (col(), row());
    };
    let input = text_input(&s.marker_text, TextStyle::new(13.0, 450.0))
        .key(MARKER_INPUT_KEY)
        .label("Marker text")
        .single_line()
        .placeholder("Optional marker text", c(MUTED))
        .w_full()
        .h(40.0)
        .px(12.0)
        .fill(c(BG))
        .radius(4.0)
        .border(1.0, c(LINE))
        .on_edit(|s: &mut State| &mut s.marker_text)
        .on_submit(|s: &mut State, _| commit(s));
    let mut swatches = row().key("marker-colors").gap(8.0).center_y();
    for (index, (color, name)) in MARKER_COLORS.iter().enumerate() {
        let selected = draft
            .color
            .as_deref()
            .map(str::to_ascii_uppercase)
            .as_deref()
            == *color;
        swatches = swatches.child(swatch(index, *color, name, selected));
    }
    let kind = if draft.start_ms == draft.end_ms {
        "POINT"
    } else {
        "RANGE"
    };
    let content = col()
        .key("marker-editor")
        .w_full()
        .min_w(0.0)
        .gap(14.0)
        .child(
            row()
                .w_full()
                .gap(10.0)
                .center_y()
                .child(
                    el().w(3.0)
                        .h(18.0)
                        .fill(color_or_default(draft.color.as_deref())),
                )
                .child(mono(
                    format!("{kind} / {}", time_text(draft.start_ms, draft.end_ms)),
                    11.0,
                    AMBER,
                )),
        )
        .child(wrapped_label("TEXT", 10.0, MUTED))
        .child(input)
        .child(wrapped_label("COLOR", 10.0, MUTED))
        .child(swatches)
        .child(wrapped_label(
            "Enter saves. Escape cancels. Text and color are optional.",
            10.0,
            MUTED,
        ));
    let mut left = row().gap(8.0);
    if draft.id.is_some() {
        left = left.child(button("marker-delete", "Delete marker", false, delete));
    }
    let footer = row().w_full().gap(8.0).justify_between().child(left).child(
        row()
            .gap(8.0)
            .child(button("marker-cancel", "Cancel", false, close))
            .child(button(
                "marker-save",
                if draft.id.is_some() {
                    "Save marker"
                } else {
                    "Add marker"
                },
                true,
                commit,
            )),
    );
    (content, footer)
}
