# Workspace visual design

## Direction

The workspace is a dense native editing surface, not a dashboard. Graphite panels and thin separators define the structure. Cyan identifies transport, playback, and source activity. Amber identifies uncolored markers and synthetic demo states. A marker can use its own color. Red is reserved for errors.

The visual hierarchy uses small uppercase metadata, compact body text, and a small number of larger headings. The source monitor is the primary composition. The transcript, chat, timeline, and inspector support it.

## Source text

The source panel uses one virtualized table: time, transcript, then chat. A fixed timestamp gutter keeps times readable. Transcript and chat columns share sparse one-second rows. Chat names and messages wrap together. Each author keeps one color. The Transcript and Chat filters expand one column and skip rows without that type of data. Original word and message times remain the seek targets.

Follow mode finds the active word, mounts its row, and reveals its text bounds. A wheel scroll pauses follow so the user can inspect another part of the source. The resume control returns to the playhead. The source panel takes 35% of the width, bounded to 376 through 760 px. The Moments panel uses 240 through 304 px. The rest goes to the monitor.

## Source monitor

The monitor has a 36 px status header, a flexible picture area, a 50 px transport bar, and a 42 px strip for In, Out, Clear, Preview, and Add clip. The empty picture area uses native Rune vector crop marks and a restrained play and marker glyph. No image assets or external artwork are required.

The default state asks for a local recording or a YouTube or Twitch link. The demo state labels its analysis as synthetic and states that video is offline. Neither state invents source media or analysis data. The monitor metadata uses source-relative timecode language to match the rest of the workspace.

The transport bar gives the current playhead the strongest text treatment. Duration remains secondary. Seek, play, and rate controls retain their existing keys and core command behavior.

## Moments

Clips and bookmarks appear in separate lists in source order. Each clip shows its source range, duration, and a Preview action. Click a label or time to seek. Label opens the clip label dialog. Edit changes a bookmark. Source details start collapsed. Jobs show progress, errors, and cancellation controls for active work.

The source timeline shades the span from a pending In to the playhead. O sets the other endpoint. Enter saves the range as a clip. Esc clears the draft. M opens a bookmark dialog, or labels the range from a pending In to the playhead. Canceling the dialog leaves In in place.

## Clip editor

Double-click a clip or use Open to switch to a sequence. The project stores edited sequences by marker ID. The source clip list stays on the left. The program monitor shows the highest active track. The inspector on the right edits track volume, segment volume, and zoom. A keyframe changes one parameter at a segment-local offset. Values interpolate linearly between keys.

The bottom timeline has three linked audio/video tracks. Track 3 is on top. A segment shows its source In time, length, and audio waveform when available. Amber points indicate zoom keys. Cyan points indicate volume keys. Stacked audio plays together. A track gap reveals lower tracks. A gap on every track gives black and silence. At the exclusive end the paused monitor holds the last picture.

Both timelines use the same shortcut handler. In the editor, the ruler shows In and Out in sequence time. Enter saves the selection as another Moment. The M key opens the label dialog. A point bookmark maps to the original time on the visible track. Each occurrence of that source frame has the same colored mark.

The source clock and sequence clock are independent. Source playback stops when the editor opens. Returning to Source restores the review workspace. No action changes transcript word times.

## Subtitles

Select Subtitles or click the amber CC lane to switch from video tools to subtitle tools. The left panel groups transcript words from one dialogue track. Click a cue to seek. The word row above the CC lane shows timed words. Click a word to split before it. Drag a teal divider to move the split or click it to merge. The inspector edits text in place and sets the style for all cues. The program monitor draws the subtitle inside the picture after video zoom. Playback updates the overlay at cue boundaries.

The CC lane uses independent sequence time. Moving an A/V segment leaves captions in place. If the move shortens the sequence, the editor removes captions beyond the new end and trims those that cross it. Check the last subtitle after the move. Undo restores the video and the captions. Regenerate after rearranging dialogue, then make manual corrections. Regeneration requires confirmation in the UI and supports Undo.

## Top bar

The top bar uses a small native vector brand mark, a compact project label, and clear session controls. The synthetic demo badge uses amber text and an outlined treatment. Import is the primary action. The API control continues to show session state.

## Implementation constraints

- Keep the existing Rune interfaces and shared core command layer.
- Keep stable automation keys, including `video-viewer`, `viewer-import`, `play`, `seek-back`, `seek-forward`, `playback-rate`, `add-marker`, `edit-marker-<id>`, marker deletion keys, `timeline-focus`, `marker-label-input`, `marker-save`, and job cancellation keys.
- Use the existing IBM Plex Sans and mono font families. Do not add font dependencies.
- Keep class colors paired with text labels in the timeline.
- Do not add card grids, decorative dashboard metrics, fake video, or fake analysis.
- Keep all UI text and documentation ASCII.

## Validation

- `cargo fmt -p cliptit-studio`
- `cargo check -p cliptit-studio`
- `cargo build -p cliptit-studio`
- `./target/debug/cliptit-studio --demo --snap artifacts/design.png`
- Empty workspace inspected at 1120 x 760 through the native `--snap` option.

Final source-table captures were inspected at 1480 x 940 and 1120 x 760. See [validation.md](validation.md) for the full check results.

ELI5 TL;DR: Read the spoken words and chat beside the same time. Click an item to seek. Scroll to inspect another moment, then resume follow when ready.
