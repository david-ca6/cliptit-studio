# Focused final UI review

Reviewed the uncommitted working tree on 2026-12-10, based on commit
`002efe13241a02226935d6ed091854cd9de15e7a`. Scope: cached timeline lanes,
source-table indices, exact seeks, follow behavior, and invalidation. No
implementation files changed during this review. Source-table tests were still
being updated while the review ran. This is a snapshot review, not final sign-off.

## Findings

1. **P2: A chat-only second can hide the active transcript word.**
   `crates/cliptit-studio/src/ui.rs:351-362` chooses the latest populated bucket
   before it searches for a transcript word. A valid word at `[9_900, 11_200)`
   belongs to the 9-second row. Chat at `10_400` creates a later row. At `10_500`,
   follow selects that chat-only row and cannot find the active word. A tall chat
   row can move the active word out of view. Resolve the current word and its
   owning row independently of the latest chat bucket. Test a word that crosses a
   second boundary with a tall chat row in the next second.

2. **P2: Word follow uses a text-highlight API with element keys.**
   `crates/cliptit-studio/src/ui.rs:367-370` passes a word's `El` key to
   `scroll_center_highlight_unless_visible_in_instant`. The words at
   `crates/cliptit-studio/src/ui/sources.rs:93` have element keys and background
   fills, but no keyed `TextHighlight`. Rune `6aa5403` searches only
   `TextHighlight` values for this argument and falls back to centering the whole
   row. Thus, tall same-second chat content can keep the word outside the visible
   area even when follow selects the correct row. Reveal the word element after
   mounting its row, or provide the expected keyed text highlight. Assert the
   word's bounds inside the source-table viewport, not just its mounted state.

No P1 or P2 issue was found in the cached timeline implementation. Its cache keys
cover project identity and revision, source duration, demo state, visible range,
width, and chat delay. Seek handlers read the current `State`. Playhead and
accessibility values rebuild outside the memoized lanes. The source table stores
indices and primitive times. It preserves original word-index ranges and keeps
untimed span text at its start time.

## Checks and remaining gaps

- Six focused timeline tests passed. They cover half-open boundaries, waveform
  levels, class legends, warm cache reuse, data and offset invalidation, viewport
  changes, multiple runtime scenes, and core seek commands.
- Three focused source-table tests passed. They cover sparse buckets, original
  word ranges over 30 seconds, delay changes, and project replacement.
- The primary agent owns the final native build, full test run, and screenshots
  at 1480 x 940 and 1120 x 760. This review did not run those checks.
- Add runtime bounds checks for the two follow cases above, zero-width final
  words, exact source end, same-ID project replacement, and seeking after a chat
  delay change. Data-only bucket assertions do not verify scroll visibility.
- Recheck this report after the active source-table changes finish.

Reviewed SHA-256 values before final test updates:

| File | SHA-256 |
| --- | --- |
| `ui/timeline.rs` | `66578096d3ba7c1d8b32dc930b6c765b4368ebc75af68f2a97e5ea5ce1b33991` |
| `ui/timeline_perf.rs` | `fb7d8ff08e33578b9b4924beb513cd56db31bc012d5a59d0899b23ed4dac1116` |
| `ui/sources.rs` | `a7510167be96bddcc611d509a1d0aaed3d8a205652de8269829b9089d79f3f0f` |
| `ui/source_table.rs` | `f979d5b4fe34a291593790dc7b3f18fed05579b6533ac01a23cbde9a82aa4f17` |
| `ui.rs` | `cd26c5f6835626a5ccf8e82e02ba72eb30922f0bd9b1d31105f2ee56f332d9fb` |

## Final re-check

Both P2 findings above were corrected after this snapshot. The active-word
interval index now resolves the word and its owning row before the chat fallback.
Each timed word has a keyed transparent `TextHighlight`, so Rune can reveal its
actual text bounds after mounting a virtualized row.

An independent Codex GPT-6.1-sol xhigh re-check on 2026-12-10 found no P1 or P2
issue in the fixes. It ran the focused timeline, source-table, and follow tests.
It also checked 960 words across 80 overlapping spans and five chat offsets
against a direct scan. All original word ranges and seek times were preserved.
A temporary Rune runtime check used 1,000 words in a tall same-second chat row.
After a seek to an initially unmounted word, that word was inside the viewport
at both 1120 x 760 and 1480 x 940. Manual wheel scrolling and resume also passed.

The primary agent then passed the full check script and inspected final native
captures at both sizes. See [validation.md](validation.md).

ELI5 TL;DR: The follow fixes passed re-check. The current spoken word stays in
view even when nearby chat makes a row tall.
