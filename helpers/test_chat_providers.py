"""Replay chat adapter tests.

The fixtures are captured provider responses with redacted identities. They are
not demo data and not model inference. Offline tests never use the network.
Set CLIPTIT_LIVE_PROVIDER_TESTS=1 to also run small public replay downloads.
"""

import contextlib
import copy
import importlib.util
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import cliptit_helper as helper

FIXTURES = Path(__file__).parent / "fixtures"
YOUTUBE_LINES = (FIXTURES / "youtube_live_chat_replay.jsonl").read_bytes().splitlines(keepends=True)
TWITCH = json.loads((FIXTURES / "twitch_replay_gql.json").read_text(encoding="utf-8"))
HAS_YT_DLP = importlib.util.find_spec("yt_dlp") is not None
HAS_CHAT_DOWNLOADER = importlib.util.find_spec("chat_downloader") is not None
LIVE = os.environ.get("CLIPTIT_LIVE_PROVIDER_TESTS") == "1"
MAINTAINED_HASH = "45111672eea2e507f8ba44d101a61862f9c56b11dee09a15634cb75cb9b9084d"


@contextlib.contextmanager
def chat_store(duration_ms=3_600_000, limit=None):
    with tempfile.TemporaryDirectory() as directory, contextlib.ExitStack() as stack:
        yield helper.ChatStore(Path(directory), stack, duration_ms, limit), Path(directory), stack


def stored(store):
    with tempfile.TemporaryDirectory() as directory, contextlib.ExitStack() as stack:
        messages = helper.new_array(stack, Path(directory))
        store.write(messages)
        return list(messages)


def youtube_line(offset, text="hello", message_id="fixture-id"):
    action = json.loads(YOUTUBE_LINES[5])
    renderer = action["replayChatItemAction"]["actions"][0]["addChatItemAction"]["item"]["liveChatTextMessageRenderer"]
    renderer.update(id=message_id, message={"runs": [{"text": text}]})
    action["replayChatItemAction"]["videoOffsetTimeMsec"] = offset
    return json.dumps(action).encode() + b"\n"


class ChatStoreTests(unittest.TestCase):
    def test_sorts_deduplicates_and_counts_on_disk(self):
        rows = [helper.chat_record(id_, "a", "A", id_, time_ms, "0")
                for id_, time_ms in (("later", 2000), ("earlier", 1000), ("later", 2000), ("at-end", 3000))]
        with chat_store(duration_ms=3000) as (store, _, _):
            for row in rows:
                store.add(row)
            store.add(None)
            self.assertEqual([row["id"] for row in stored(store)], ["earlier", "later"])
            self.assertEqual((store.provider_messages, store.duplicates, store.skipped, store.outside_source),
                             (5, 1, 1, 1))

    def test_limit_counts_unique_messages_inside_the_source(self):
        with chat_store(duration_ms=3000, limit=2) as (store, _, _):
            store.add(helper.chat_record("a", "x", "X", "a", 0, "0"))
            store.add(helper.chat_record("a", "x", "X", "a", 0, "0"))
            store.add(helper.chat_record("late", "x", "X", "late", 5000, "5"))
            store.add(None)
            with self.assertRaises(helper.ChatStop) as stop:
                store.add(helper.chat_record("b", "y", "Y", "b", 10, "0.01"))
            self.assertEqual(stop.exception.reason, "limit")
            self.assertEqual(len(stored(store)), 2)

    def test_cancellation_flag_stops_a_provider_that_swallows_exceptions(self):
        with chat_store() as (store, _, _):
            helper.CANCEL_REQUESTED.set()
            try:
                with self.assertRaises(helper.HelperError) as error:
                    store.add(None)
            finally:
                helper.CANCEL_REQUESTED.clear()
            self.assertEqual(error.exception.code, "cancelled")


class YouTubeNormalizationTests(unittest.TestCase):
    def test_captured_replay_keeps_exact_offsets_ids_authors_and_emoji(self):
        with chat_store() as (store, _, _):
            helper.youtube_fragment_consumer(store)(b"".join(YOUTUBE_LINES))
            rows = stored(store)
        expected = []
        for line in YOUTUBE_LINES:
            replay = json.loads(line)["replayChatItemAction"]
            item = replay["actions"][0].get("addChatItemAction", {}).get("item", {})
            renderer = item.get("liveChatTextMessageRenderer") or item.get("liveChatPaidMessageRenderer")
            if renderer:
                expected.append((int(replay["videoOffsetTimeMsec"]), renderer["id"], renderer["authorExternalChannelId"]))
        self.assertEqual(len(expected), 8)
        self.assertEqual((store.provider_messages, store.skipped, store.duplicates), (8, 0, 0))
        self.assertEqual(store.ignored_actions, 3)  # Engagement notice, paid ticker, and placeholder.
        self.assertEqual([(row["time_ms"], row["id"], row["author_id"]) for row in rows], sorted(expected))
        self.assertTrue(all(type(row["time_ms"]) is int for row in rows))
        by_text = {row["text"]: row for row in rows}
        paid = by_text["DREAM TEAM FOR THE WIN :red_heart:"]
        self.assertEqual((paid["id"], paid["author"], paid["author_id"], paid["author_name"]),
                         ("ChwKGkNOVzU3UGI5d09zQ0ZmRUJyUVlkNktBTUpB", "UCfixtureViewer000000001",
                          "UCfixtureViewer000000001", "@fixture-viewer-1"))
        self.assertIn("i think they put dream and techno on the same team on purpose. nyway:pig::red_heart:", by_text)
        for row in rows:
            self.assertEqual(row["source_time_seconds"], str(helper.Decimal(row["time_ms"]).scaleb(-3)))
            self.assertTrue(row["author"].startswith("UCfixtureViewer"))

    def test_offsets_are_exact_integer_milliseconds(self):
        with chat_store() as (store, _, _):
            helper.youtube_fragment_consumer(store)(youtube_line("10014", message_id="exact"))
            self.assertEqual(stored(store)[0]["time_ms"], 10014)

    def test_negative_and_noninteger_offsets_are_counted_not_guessed(self):
        with chat_store() as (store, _, _):
            consume = helper.youtube_fragment_consumer(store)
            consume(youtube_line("-1500", message_id="preroll") + youtube_line("1.5", message_id="fraction")
                    + youtube_line(None, message_id="missing") + youtube_line("20", message_id="kept"))
            self.assertEqual((store.skipped, [row["id"] for row in stored(store)]), (3, ["kept"]))

    def test_stops_after_a_page_that_is_entirely_past_the_source(self):
        with chat_store(duration_ms=1000) as (store, _, _):
            consume = helper.youtube_fragment_consumer(store)
            consume(youtube_line("900", message_id="inside") + youtube_line("1200", message_id="after"))
            with self.assertRaises(helper.ChatStop) as stop:
                consume(youtube_line("1000", message_id="end") + youtube_line("1400", message_id="later"))
            self.assertEqual(stop.exception.reason, "source_end")
            self.assertEqual((store.outside_source, [row["id"] for row in stored(store)]), (3, ["inside"]))

    def test_malformed_provider_line_is_a_parse_error(self):
        with chat_store() as (store, _, _):
            with self.assertRaises(helper.HelperError) as error:
                helper.youtube_fragment_consumer(store)(b'{"replayChatItemAction":\n')
            self.assertEqual(error.exception.code, "chat_parse_failed")

    def test_emoji_without_shortcuts_uses_emoji_id(self):
        runs = {"runs": [{"text": "a "}, {"emoji": {"emojiId": "UCchannel/custom", "shortcuts": []}},
                         {"emoji": {"emojiId": "x", "shortcuts": [":wave:"]}}, {"unknown": True}]}
        self.assertEqual(helper.youtube_runs_text(runs), "a UCchannel/custom:wave:")


class FakeLiveChatFD:
    """Mimic the yt-dlp FragmentFD calls that the streaming subclass overrides."""

    pages: list[bytes] = []
    part_sizes: list[int] = []

    def __init__(self, ydl, params):
        self.ydl = ydl
        self.params = params

    def download(self, filename, info_dict, subtitle=False):
        return self.real_download(filename, info_dict), True

    def real_download(self, filename, info_dict):
        FakeLiveChatFD.info = info_dict
        ctx = {"tmpfilename": filename + ".part", "dest_stream": open(filename + ".part", "wb")}
        for page in self.pages:
            ctx["fragment_filename_sanitized"] = "page"
            self._append_fragment(ctx, page)
            FakeLiveChatFD.part_sizes.append(os.path.getsize(ctx["tmpfilename"]))
        return self._finish_frag_download(ctx, info_dict)

    def _append_fragment(self, ctx, frag_content):
        ctx["dest_stream"].write(frag_content)
        ctx["dest_stream"].flush()
        del ctx["fragment_filename_sanitized"]

    def _finish_frag_download(self, ctx, info_dict):
        raise AssertionError("The streaming adapter must replace raw chat finalization.")

    @staticmethod
    def try_remove(path):
        Path(path).unlink(missing_ok=True)


class FakeDownloadError(Exception):
    def __init__(self, message, exc_info=None):
        super().__init__(message)
        self.exc_info = exc_info


class FakeExtractorError(Exception):
    def __init__(self, message, expected=False):
        super().__init__(message)
        self.expected = expected


def fake_youtube(info):
    class YoutubeDL:
        def __init__(self, params):
            YoutubeDL.params_seen = params
            self.params = params

        def __enter__(self):
            return self

        def __exit__(self, *_):
            return False

        def extract_info(self, url, download=True):
            assert download is False
            if isinstance(info, Exception):
                raise info
            return info

    yt_dlp = SimpleNamespace(YoutubeDL=YoutubeDL, utils=SimpleNamespace(DownloadError=FakeDownloadError,
                                                                        ExtractorError=FakeExtractorError))
    modules = {"yt_dlp": yt_dlp, "yt_dlp.downloader.youtube_live_chat": SimpleNamespace(YoutubeLiveChatFD=FakeLiveChatFD)}
    return patch.object(helper, "optional_import", side_effect=lambda name, _extra: modules[name]), YoutubeDL


def replay_info(protocol="youtube_live_chat_replay", live_status="was_live"):
    return {"id": "zVCs9Cug_qM", "live_status": live_status, "http_headers": {"User-Agent": "fixture"},
            "requested_subtitles": {"live_chat": {"url": "https://www.youtube.com/watch?v=zVCs9Cug_qM", "ext": "json",
                                                  "video_id": "zVCs9Cug_qM", "protocol": protocol}}}


class YouTubeAdapterTests(unittest.TestCase):
    URL = "https://www.youtube.com/watch?v=zVCs9Cug_qM"

    def run_chat(self, info, pages, duration_ms=3_600_000, limit=None):
        FakeLiveChatFD.pages = pages
        FakeLiveChatFD.part_sizes = []
        imports, ydl = fake_youtube(info)
        request = {"url": self.URL, "duration_ms": duration_ms}
        if limit is not None:
            request["limit"] = limit
        with tempfile.TemporaryDirectory() as directory, contextlib.ExitStack() as stack, imports:
            result = helper.download_chat(request, Path(directory), stack)
            result["chat"] = list(result["chat"])
        return result, ydl

    def test_pages_stream_into_normalized_chat_without_raw_chat_on_disk(self):
        result, ydl = self.run_chat(replay_info(), [b"", b"".join(YOUTUBE_LINES[:6]), b"".join(YOUTUBE_LINES[6:])])
        self.assertEqual((result["message_count"], result["availability"], result["stop_reason"]), (8, "available", "complete"))
        self.assertEqual((result["provider"], result["provider_messages"], result["ignored_provider_actions"]), ("youtube", 8, 3))
        self.assertEqual(FakeLiveChatFD.part_sizes, [0, 0, 0])
        self.assertEqual(FakeLiveChatFD.info["http_headers"], {"User-Agent": "fixture"})
        params = ydl.params_seen
        self.assertTrue(params["skip_download"] and params["writesubtitles"])
        self.assertEqual((params["subtitleslangs"], params["subtitlesformat"]), (["live_chat"], "json"))
        self.assertFalse({"cookiefile", "cookiesfrombrowser", "username", "password"} & params.keys())
        self.assertEqual(params["socket_timeout"], helper.CHAT_REQUEST_TIMEOUT_SECONDS)
        self.assertFalse(result["synthetic"])

    def test_limit_stops_retrieval_and_marks_the_result(self):
        result, _ = self.run_chat(replay_info(), [b"".join(YOUTUBE_LINES[:6]), b"".join(YOUTUBE_LINES[6:])], limit=2)
        self.assertEqual((result["message_count"], result["stop_reason"], result["limit_reached"], result["limited"]),
                         (2, "limit", True, True))
        self.assertEqual(FakeLiveChatFD.part_sizes, [])  # Retrieval stopped inside the first page.

    def test_empty_replay_is_a_clean_empty_result(self):
        result, _ = self.run_chat(replay_info(), [b"", b""])
        self.assertEqual((result["message_count"], result["provider_messages"], result["availability"]),
                         (0, 0, "empty_or_unavailable"))

    def test_missing_replay_live_stream_and_refused_video_are_distinct(self):
        no_replay = replay_info()
        no_replay["requested_subtitles"] = {}
        cases = [(no_replay, "chat_unavailable"),
                 (replay_info(protocol="youtube_live_chat", live_status="is_live"), "unsupported_source"),
                 (replay_info(live_status="is_upcoming"), "unsupported_source"),
                 (FakeDownloadError("Video unavailable", (None, FakeExtractorError("Video unavailable", True), None)),
                  "chat_unavailable"),
                 (FakeDownloadError("HTTP Error 503", (None, FakeExtractorError("HTTP Error 503"), None)),
                  "chat_provider_error")]
        for info, code in cases:
            with self.subTest(code=code), self.assertRaises(helper.HelperError) as error:
                self.run_chat(info, [])
            self.assertEqual(error.exception.code, code)

    def test_incompatible_yt_dlp_reports_the_installed_version(self):
        imports, _ = fake_youtube(replay_info())
        with imports as optional_import, patch.object(helper, "package_version", return_value="2020.01.01"):
            modules = {"yt_dlp": SimpleNamespace(), "yt_dlp.downloader.youtube_live_chat": SimpleNamespace()}
            optional_import.side_effect = lambda name, _extra: modules[name]
            with chat_store() as (store, directory, stack), self.assertRaises(helper.HelperError) as error:
                helper.youtube_chat(self.URL, store, directory, stack)
        self.assertEqual(error.exception.code, "missing_dependency")
        self.assertIn("2020.01.01", error.exception.message)


def twitch_message(message_id, seconds, author="1", text="hi"):
    return {"message_id": message_id, "time_in_seconds": seconds, "author": {"id": author, "name": f"viewer{author}"},
            "message": text}


def fake_twitch(messages=(), error_name=None, metadata_hash=MAINTAINED_HASH):
    class TwitchChatDownloader:
        _OPERATION_HASHES = {"VideoMetadata": "retired", "VideoCommentsByOffsetOrCursor": "comments"}

        def __init__(self, **kwargs):
            self.requests = []

        def _session_post(self, url, **kwargs):
            self.requests.append(kwargs)

        def _session_get(self, url, **kwargs):
            self.requests.append(kwargs)

        def close(self):
            pass

    class ChatDownloader:
        def __init__(self):
            self.init_params = {"headers": None, "cookies": None, "proxy": None}
            self.sessions = {}

        def get_chat(self, **options):
            ChatDownloader.options = options
            ChatDownloader.site = site = self.sessions["TwitchChatDownloader"]
            site._session_post("https://gql.twitch.tv/gql", json=[])
            if error_name:
                raise getattr(errors, error_name)("provider said no")
            return iter(messages)

        def close(self):
            pass

    errors = SimpleNamespace(VideoUnavailable=type("VideoUnavailable", (Exception,), {}),
                             ParsingError=type("ParsingError", (Exception,), {}),
                             RetriesExceeded=type("RetriesExceeded", (Exception,), {}))
    modules = {"chat_downloader": SimpleNamespace(ChatDownloader=ChatDownloader),
               "chat_downloader.sites.twitch": SimpleNamespace(TwitchChatDownloader=TwitchChatDownloader),
               "chat_downloader.errors": errors,
               "yt_dlp.extractor.twitch": SimpleNamespace(TwitchBaseIE=SimpleNamespace(
                   _OPERATION_HASHES={"VideoMetadata": metadata_hash} if metadata_hash else {}))}
    return patch.object(helper, "optional_import", side_effect=lambda name, _extra: modules[name]), ChatDownloader, errors


class TwitchAdapterTests(unittest.TestCase):
    URL = "https://www.twitch.tv/videos/87136772"

    def run_chat(self, imports, duration_ms=3_600_000, limit=None):
        request = {"url": self.URL, "duration_ms": duration_ms}
        if limit is not None:
            request["limit"] = limit
        with tempfile.TemporaryDirectory() as directory, contextlib.ExitStack() as stack, imports:
            result = helper.download_chat(request, Path(directory), stack)
            result["chat"] = list(result["chat"])
        return result

    def test_uses_maintained_hash_bounded_requests_and_no_interactive_retry(self):
        imports, downloader, _ = fake_twitch([twitch_message("b", 2), twitch_message("a", 1)])
        result = self.run_chat(imports)
        options = downloader.options
        self.assertEqual((options["max_attempts"], options["retry_timeout"], options["interruptible_retry"]),
                         (2, 1, False))
        self.assertNotIn("timeout", options)  # chat-downloader would end the whole replay after that time.
        self.assertNotIn("max_messages", options)
        self.assertEqual(downloader.site._OPERATION_HASHES["VideoMetadata"], MAINTAINED_HASH)
        self.assertEqual(downloader.site._OPERATION_HASHES["VideoCommentsByOffsetOrCursor"], "comments")
        self.assertEqual(downloader.site.requests[0]["timeout"], helper.CHAT_REQUEST_TIMEOUT_SECONDS)
        self.assertEqual([row["id"] for row in result["chat"]], ["a", "b"])
        self.assertEqual((result["provider"], result["stop_reason"], result["adapter"]["video_metadata_query"]),
                         ("twitch", "complete", "yt-dlp TwitchBaseIE"))

    def test_limit_counts_stored_messages_not_skipped_ones(self):
        messages = [twitch_message("pre", -1), twitch_message("a", 1), twitch_message("a", 1), twitch_message("b", 2),
                    twitch_message("c", 3)]
        result = self.run_chat(fake_twitch(messages)[0], limit=2)
        self.assertEqual([row["id"] for row in result["chat"]], ["a", "b"])
        self.assertEqual((result["skipped_without_source_time"], result["duplicate_messages"], result["stop_reason"]),
                         (1, 1, "limit"))

    def test_full_replay_passes_multiple_progress_commit_boundaries(self):
        messages = [twitch_message(f"message-{index}", index / 10) for index in range(2501)]
        result = self.run_chat(fake_twitch(messages)[0])
        self.assertEqual(result["message_count"], 2501)
        self.assertEqual(result["provider_messages"], 2501)
        self.assertEqual(result["stop_reason"], "complete")
        self.assertEqual(result["chat"][999]["id"], "message-999")
        self.assertEqual(result["chat"][-1]["time_ms"], 250000)

    def test_stops_at_the_first_message_past_the_source(self):
        messages = [twitch_message("a", 1), twitch_message("end", 3), twitch_message("never", 4)]
        result = self.run_chat(fake_twitch(messages)[0], duration_ms=3000)
        self.assertEqual((result["message_count"], result["skipped_outside_source"], result["stop_reason"],
                          result["provider_messages"]), (1, 1, "source_end", 2))

    def test_provider_failures_are_distinct(self):
        for name, code in (("VideoUnavailable", "chat_unavailable"), ("ParsingError", "chat_parse_failed"),
                           ("RetriesExceeded", "chat_provider_error")):
            with self.subTest(name=name), self.assertRaises(helper.HelperError) as error:
                self.run_chat(fake_twitch(error_name=name)[0])
            self.assertEqual(error.exception.code, code)
            self.assertEqual(error.exception.details, f"{name}: provider said no")

    def test_missing_maintained_hash_names_the_yt_dlp_version(self):
        imports = fake_twitch(metadata_hash=None)[0]
        with patch.object(helper, "package_version", return_value="2025.01.26"), \
                self.assertRaises(helper.HelperError) as error:
            self.run_chat(imports)
        self.assertEqual(error.exception.code, "missing_dependency")
        self.assertIn("yt-dlp 2025.01.26", error.exception.message)


@unittest.skipUnless(HAS_CHAT_DOWNLOADER and HAS_YT_DLP, "chat-downloader and yt-dlp are not installed")
class TwitchCapturedResponseTests(unittest.TestCase):
    """Run the installed chat-downloader parser on captured Twitch GQL responses."""

    def run_vod(self, case, limit=None):
        from chat_downloader.sites.twitch import TwitchChatDownloader
        from yt_dlp.extractor.twitch import TwitchBaseIE
        sent = []

        def fake_gql(_site, ops):
            op = ops[0] if isinstance(ops, list) else ops
            name = op.get("operationName")
            sent.append((name, op.get("extensions", {}).get("persistedQuery", {}).get("sha256Hash")))
            if name == "VideoMetadata":
                return copy.deepcopy(case["video_metadata"])
            if name == "ChatList_Badges":
                return copy.deepcopy(TWITCH["badges_stub"])
            if name == "VideoCommentsByOffsetOrCursor":
                index = 1 if op["variables"].get("cursor") else 0
                return copy.deepcopy(case["comment_pages"][index])
            raise AssertionError(f"Unexpected Twitch operation {name}")

        request = {"url": f"https://www.twitch.tv/videos/{case['vod_id']}", "duration_ms": 3_600_000}
        if limit is not None:
            request["limit"] = limit
        with patch.object(TwitchChatDownloader, "_download_base_gql", fake_gql), \
                tempfile.TemporaryDirectory() as directory, contextlib.ExitStack() as stack:
            result = helper.download_chat(request, Path(directory), stack)
            result["chat"] = list(result["chat"])
        self.assertEqual(sent[0], ("VideoMetadata", TwitchBaseIE._OPERATION_HASHES["VideoMetadata"]))
        return result, sent

    def test_available_replay_pages_through_real_parser(self):
        result, sent = self.run_vod(TWITCH["available"])
        comments = [hash_ for name, hash_ in sent if name == "VideoCommentsByOffsetOrCursor"]
        self.assertEqual(comments, [TWITCH["comments_hash"]] * 2)
        edges = [edge["node"] for page in TWITCH["available"]["comment_pages"]
                 for edge in page[0]["data"]["video"]["comments"]["edges"]]
        self.assertEqual([row["id"] for row in result["chat"]], [node["id"] for node in edges])
        self.assertEqual([row["time_ms"] for row in result["chat"]], [node["contentOffsetSeconds"] * 1000 for node in edges])
        # A deleted Twitch account has commenter null. Keep the message with the placeholder author.
        self.assertIn(None, [node["commenter"] for node in edges])
        self.assertEqual([row["author_id"] for row in result["chat"]],
                         [(node["commenter"] or {}).get("id", "unknown") for node in edges])
        self.assertEqual(result["chat"][0]["text"], "9 PogChamp")
        self.assertEqual((result["message_count"], result["stop_reason"]), (8, "complete"))

    def test_empty_replay_is_clean(self):
        result, _ = self.run_vod(TWITCH["empty"])
        self.assertEqual((result["message_count"], result["provider_messages"], result["availability"]),
                         (0, 0, "empty_or_unavailable"))

    def test_deleted_replay_is_unavailable(self):
        with self.assertRaises(helper.HelperError) as error:
            self.run_vod(TWITCH["deleted"])
        self.assertEqual(error.exception.code, "chat_unavailable")

    def test_installed_yt_dlp_hash_matches_the_captured_request(self):
        self.assertEqual(helper.twitch_video_metadata_hash(), TWITCH["video_metadata_hash"])


@unittest.skipUnless(HAS_YT_DLP, "yt-dlp is not installed")
class YouTubeInstalledDownloaderTests(unittest.TestCase):
    """Run the installed yt-dlp live chat downloader on captured pages without network access."""

    def test_real_live_chat_downloader_streams_captured_pages(self):
        import yt_dlp
        from yt_dlp.downloader.fragment import FragmentFD
        initial = {"contents": {"twoColumnWatchNextResults": {"conversationBar": {"liveChatRenderer": {
            "continuations": [{"reloadContinuationData": {"continuation": "fixture-continuation-0"}}]}}}}}
        ytcfg = {"INNERTUBE_API_KEY": "fixture-key", "INNERTUBE_CONTEXT": {
            "client": {"clientName": "WEB", "clientVersion": "2.20261210", "visitorData": "fixture"}}}
        watch = (f"<script>var ytInitialData = {json.dumps(initial)};</script>"
                 f"<script>ytcfg.set({json.dumps(ytcfg)});</script>").encode()

        def page(lines, continuation):
            content = {"actions": [json.loads(line) for line in lines]}
            if continuation:
                content["continuations"] = [{"liveChatReplayContinuationData": {"continuation": continuation}}]
            return json.dumps({"continuationContents": {"liveChatContinuation": content}}).encode()

        responses = [watch, page(YOUTUBE_LINES[:6], "fixture-continuation-1"), page(YOUTUBE_LINES[6:], None)]
        requested = []

        def fake_fragment(fd, ctx, url, info_dict, headers=None, request_data=None):
            path = Path(f"{ctx['tmpfilename']}-Frag{len(requested)}")
            path.write_bytes(responses[len(requested)])
            requested.append(url)
            ctx["fragment_filename_sanitized"] = str(path)
            return True

        info = replay_info()
        with patch.object(FragmentFD, "_download_fragment", fake_fragment), \
                patch.object(yt_dlp.YoutubeDL, "extract_info", return_value=info), \
                tempfile.TemporaryDirectory() as directory, contextlib.ExitStack() as stack:
            result = helper.download_chat({"url": YouTubeAdapterTests.URL, "duration_ms": 3_600_000},
                                          Path(directory), stack)
            result["chat"] = list(result["chat"])
            leftovers = [path.name for path in Path(directory).rglob("*") if path.is_file()]
        self.assertEqual(len(requested), 3)
        self.assertIn("live_chat_replay?continuation=fixture-continuation-0", requested[1])
        self.assertEqual((result["message_count"], result["ignored_provider_actions"], result["stop_reason"]),
                         (8, 3, "complete"))
        self.assertEqual(result["adapter"]["name"], "yt-dlp")
        self.assertFalse([name for name in leftovers if "live_chat" in name or "Frag" in name])


class ChatCancellationTests(unittest.TestCase):
    def test_sigterm_stops_a_provider_that_swallows_the_cancel_exception(self):
        script = """
import sys, time
import cliptit_helper as helper

def swallowing_provider(url, store, directory, stack):
    while True:
        try:
            time.sleep(0.02)
        except Exception:
            pass  # yt-dlp's requests handler wraps any exception and retries.
        store.add(None)

helper.CHAT_ADAPTERS["youtube"] = swallowing_provider
sys.exit(helper.main(["download-chat", "--request", sys.argv[1], "--output", sys.argv[2]]))
"""
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            request = root / "request.json"
            output = root / "result.json"
            request.write_text(json.dumps({"format_version": 1, "source_id": "cancel", "output_dir": str(root),
                                           "url": YouTubeAdapterTests.URL, "duration_ms": 1000}))
            process = subprocess.Popen([sys.executable, "-c", script, str(request), str(output)],
                                       cwd=Path(helper.__file__).parent, stdin=subprocess.DEVNULL,
                                       stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
            try:
                for line in process.stderr:
                    if json.loads(line).get("phase") == "chat":
                        break
                process.send_signal(signal.SIGTERM)
                self.assertEqual(process.wait(timeout=10), 130)
            finally:
                if process.poll() is None:
                    process.kill()
                    process.wait()
                process.stderr.close()
            self.assertEqual(json.loads(output.read_text())["error"]["code"], "cancelled")
            self.assertEqual(sorted(path.name for path in root.iterdir()), ["request.json", "result.json"])


@unittest.skipUnless(LIVE and HAS_YT_DLP and HAS_CHAT_DOWNLOADER,
                     "Set CLIPTIT_LIVE_PROVIDER_TESTS=1 with the downloads extra to run public replay tests")
class LiveProviderTests(unittest.TestCase):
    """Small public replay downloads. No cookies or credentials are used."""

    def run_helper(self, url, duration_ms, limit=None):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            request = {"format_version": 1, "source_id": "live", "output_dir": str(root), "url": url,
                       "duration_ms": duration_ms}
            if limit is not None:
                request["limit"] = limit
            (root / "request.json").write_text(json.dumps(request))
            process = subprocess.run([sys.executable, str(Path(helper.__file__)), "download-chat", "--request",
                                      str(root / "request.json"), "--output", str(root / "result.json")],
                                     stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=180)
            result = json.loads((root / "result.json").read_text())
            self.assertEqual(process.stdout, "")
            self.assertEqual(sorted(path.name for path in root.iterdir()), ["request.json", "result.json"])
            return process.returncode, result

    def assert_messages(self, data, provider, count):
        self.assertEqual((data["provider"], data["message_count"], data["availability"]), (provider, count, "available"))
        self.assertFalse(data["synthetic"])
        times = [row["time_ms"] for row in data["chat"]]
        self.assertEqual(times, sorted(times))
        self.assertTrue(all(isinstance(value, int) and value >= 0 for value in times))
        self.assertTrue(all(row["id"] and row["author_id"] for row in data["chat"]))

    def test_youtube_premiere_replay(self):
        code, result = self.run_helper("https://www.youtube.com/watch?v=zVCs9Cug_qM", 36_000_000, limit=30)
        self.assertEqual(code, 0, result)
        self.assert_messages(result["data"], "youtube", 30)
        self.assertEqual(result["data"]["stop_reason"], "limit")

    def test_youtube_stream_replay_stops_at_source_end(self):
        code, result = self.run_helper("https://www.youtube.com/watch?v=wXspodtIxYU", 15_000)
        self.assertEqual(code, 0, result)
        self.assertEqual(result["data"]["stop_reason"], "source_end")
        self.assertTrue(all(row["time_ms"] < 15_000 for row in result["data"]["chat"]))

    def test_youtube_video_without_replay(self):
        code, result = self.run_helper("https://www.youtube.com/watch?v=jNQXAC9IVRw", 19_064)
        self.assertEqual((code, result["error"]["code"]), (1, "chat_unavailable"))

    def test_twitch_replay(self):
        code, result = self.run_helper("https://www.twitch.tv/videos/87136772", 15_795_000, limit=25)
        self.assertEqual(code, 0, result)
        self.assert_messages(result["data"], "twitch", 25)

    def test_twitch_empty_replay(self):
        code, result = self.run_helper("https://www.twitch.tv/videos/2946853421", 30_789)
        self.assertEqual(code, 0, result)
        self.assertEqual((result["data"]["message_count"], result["data"]["provider_messages"]), (0, 0))

    def test_twitch_deleted_replay(self):
        code, result = self.run_helper("https://www.twitch.tv/videos/2945025525", 30_000)
        self.assertEqual((code, result["error"]["code"]), (1, "chat_unavailable"))


if __name__ == "__main__":
    unittest.main()
