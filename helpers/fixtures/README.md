# Replay chat provider fixtures

These files are captured provider data. They are not demo data and they are
not model inference. Tests use them to check the replay chat adapters offline.

## youtube_live_chat_replay.jsonl

- Source: yt-dlp 2026.12.06 `live_chat` JSON subtitle output, captured on
  2026-12-10 from two public YouTube replays (`zVCs9Cug_qM` and `wXspodtIxYU`).
- Each line is one raw `replayChatItemAction` action, as yt-dlp writes it.
- The file keeps 11 of the captured lines: one viewer engagement notice, one
  paid message with an emoji run, one paid ticker, text messages with and
  without emoji runs, and one placeholder item.
- Offsets, message IDs, message runs, and emoji objects are unchanged.
- Viewer channel IDs and display names are replaced with stable placeholders.
  Author photos, badges, context menus, and tracking fields are removed.

## twitch_replay_gql.json

- Source: Twitch GQL responses for public replays, captured on 2026-12-10
  through chat-downloader 0.2.8 with the yt-dlp 2026.12.06 `VideoMetadata`
  persisted-query hash.
- `available` is replay `87136772`. The first eight captured comments are
  split into two pages. The first page reports `hasNextPage: true`.
- `empty` is replay `2946853421`. Twitch returned no comments.
- `deleted` is replay `2945025525`. Twitch returned `video: null`.
- Commenter IDs, logins, and display names, the channel owner, the title, and
  the thumbnail are replaced. Comment IDs, offsets, and message fragments are
  unchanged.
- `badges_stub` is an edited, empty `ChatList_Badges` response. The captured
  badge list was 300 KB and the adapter does not use badges.
