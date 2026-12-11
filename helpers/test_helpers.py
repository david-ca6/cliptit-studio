"""Adapter tests use generated audio and mocked model outputs, never weights."""

import contextlib
import io
import json
import math
import os
from pathlib import Path
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import time
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import cliptit_helper as helper


class ProtocolTests(unittest.TestCase):
    def test_doctor_reports_missing_packages_without_importing_models(self):
        available = {"yt_dlp", "chat_downloader", "tensorflow", "tensorflow_hub", "numpy"}
        output = io.StringIO()
        with patch.object(helper.importlib.util, "find_spec", side_effect=lambda name: object() if name in available else None), \
                patch.object(helper.importlib.metadata, "version", return_value="test-version"), \
                patch.object(helper.shutil, "which", side_effect=lambda name: "/tools/" + name), \
                contextlib.redirect_stdout(output):
            self.assertEqual(helper.main(["doctor", "--native-asr", "local-asr"]), 0)
        report = json.loads(output.getvalue())
        self.assertTrue(report["features"]["native_transcription"]["ready"])
        self.assertTrue(report["features"]["vod_download"]["ready"])
        self.assertEqual(report["features"]["yamnet"]["missing"], ["pkg_resources"])
        self.assertFalse(report["features"]["yamnet"]["ready"])
        self.assertEqual(report["programs"]["native_asr"], "/tools/local-asr")
        self.assertEqual(report["features"]["parakeet_python"]["missing"], ["nemo", "torch", "torchaudio"])
        self.assertEqual(report["features"]["cohere_python"]["missing"], ["transformers", "torch"])

    def test_doctor_requires_both_replay_chat_adapters(self):
        output = io.StringIO()
        with patch.object(helper.importlib.util, "find_spec", side_effect=lambda name: object() if name == "chat_downloader" else None), \
                patch.object(helper.importlib.metadata, "version", return_value="test-version"), \
                patch.object(helper.shutil, "which", return_value=None), contextlib.redirect_stdout(output):
            helper.doctor([])
        feature = json.loads(output.getvalue())["features"]["replay_chat"]
        self.assertFalse(feature["ready"])
        self.assertEqual(feature["missing"], ["yt_dlp"])

    def test_native_diagnostics_remain_json_and_stdout_stays_empty(self):
        script = """
import os
import cliptit_helper as helper
with helper.library_diagnostics():
    os.write(1, b'native stdout\\n')
    os.write(2, b'native stderr\\n')
    print('python stdout')
    helper.emit('progress', decoded_ms=100)
"""
        process = subprocess.run([sys.executable, "-c", script], cwd=Path(helper.__file__).parent,
                                 capture_output=True, text=True)
        self.assertEqual(process.returncode, 0, process.stderr)
        self.assertEqual(process.stdout, "")
        records = [json.loads(line) for line in process.stderr.splitlines()]
        messages = {value.get("message") for value in records}
        self.assertTrue({"native stdout", "native stderr", "python stdout"}.issubset(messages))
        self.assertTrue(any(value["event"] == "progress" for value in records))

    def test_provider_urls_are_strict(self):
        for url in ("https://youtu.be/dQw4w9WgXcQ", "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
                    "https://www.twitch.tv/videos/123456789"):
            self.assertEqual(helper.validate_url(url), url)
        for url in ("file:///etc/passwd", "https://youtube.com.attacker.test/watch?v=dQw4w9WgXcQ",
                    "https://attacker.test/@youtube.com", "https://youtube.com/playlist?list=123",
                    "https://user@youtube.com/watch?v=dQw4w9WgXcQ", "https://youtube.com:443/watch?v=dQw4w9WgXcQ",
                    "https://twitch.tv/channel", "https://127.0.0.1/videos/123", "--exec=anything"):
            with self.subTest(url=url), self.assertRaises(helper.HelperError):
                helper.validate_url(url)

    def test_seconds_round_to_integer_ms_without_binary_float_drift(self):
        self.assertEqual(helper.seconds_to_ms("1.2345"), 1235)
        self.assertEqual(helper.seconds_to_ms(0), 0)
        for invalid in (None, "NaN", "Infinity", -0.1):
            with self.subTest(value=invalid), self.assertRaises(helper.HelperError):
                helper.seconds_to_ms(invalid)

    def test_source_timeline_uses_container_origin_and_relative_stream_end(self):
        metadata = {"format": {"start_time": "5.0"},
                    "streams": [{"codec_type": "audio", "start_time": "6.0", "duration": "2.0"},
                                {"codec_type": "video", "start_time": "5.0", "duration": "4.0"}]}
        origin, duration = helper.source_timeline(metadata)
        self.assertEqual(str(origin), "5.0")
        self.assertEqual(duration, 4000)
        metadata["format"]["start_time"] = "-5.0"
        metadata["format"]["duration"] = "4.0"
        origin, duration = helper.source_timeline(metadata)
        self.assertEqual((str(origin), duration), ("-5.0", 4000))

    def test_chat_keeps_ids_authors_and_source_time(self):
        result = helper.normalize_chat({"message_id": "message", "time_in_seconds": 12.3456,
                                        "author": {"id": "author-id", "name": "Display"}, "message": "Hello"}, 0)
        self.assertEqual((result["id"], result["author"], result["author_name"], result["time_ms"]),
                         ("message", "author-id", "Display", 12346))
        self.assertIsNone(helper.normalize_chat({"timestamp": 123456789, "message": "wall clock"}, 1))
        self.assertIsNone(helper.normalize_chat({"time_in_seconds": -3}, 2))

    def test_preserve_real_word_timestamps_and_chunk_offset(self):
        values = [{"text": "Their", "timestamp": (0.98, 1.14)}, {"text": "thermal", "timestamp": (1.14, 1.58)}]
        result = helper.timed_words(values, 30000, 30000, "cohere")
        self.assertEqual([(v["start_ms"], v["end_ms"]) for v in result], [(30980, 31140), (31140, 31580)])
        self.assertEqual(result[0]["model_start_seconds"], "0.98")
        zero_width = helper.timed_words([{"word": "subword", "start": 0.2, "end": 0.2}], 0, 30000, "nemo")
        self.assertEqual((zero_width[0]["start_ms"], zero_width[0]["end_ms"]), (200, 200))
        for invalid in ([{"text": "word", "timestamp": (None, None)}],
                        [{"text": "word", "timestamp": (1, 0)}],
                        [{"text": "word", "timestamp": (1, 50)}],
                        [{"text": "one", "timestamp": (0, 2)}, {"text": "two", "timestamp": (1, 3)}]):
            with self.assertRaises(helper.HelperError):
                helper.timed_words(invalid, 0, 30000, "cohere")

    def test_weighted_waveform_pyramid_keeps_partial_bucket_energy(self):
        with tempfile.TemporaryDirectory() as directory, contextlib.ExitStack() as stack:
            peaks = helper.new_array(stack, Path(directory))
            reduced = helper.new_array(stack, Path(directory))
            peaks.append(helper.peak_from_samples([1.0] * 10, 0, 1000))
            peaks.append(helper.peak_from_samples([0.0] * 5, 10, 1000))
            helper.coarsen_peaks(peaks, reduced)
            peak = list(reduced)[0]
            self.assertAlmostEqual(peak["rms"], math.sqrt(10 / 15))
            self.assertEqual((peak["start_ms"], peak["end_ms"], peak["min"], peak["max"]), (0, 15, 0, 1))
            stream = io.StringIO()
            helper.write_json(stream, {"peaks": peaks, "levels": [{"peaks": reduced}]})
            self.assertEqual(len(json.loads(stream.getvalue())["peaks"]), 2)

    def test_models_do_not_download_by_default(self):
        self.assertFalse(helper.model_download_allowed({}))
        with tempfile.TemporaryDirectory() as directory, contextlib.ExitStack() as stack:
            source = Path(directory) / "source.wav"
            source.touch()
            request = {"input_path": str(source), "model": "parakeet-v3"}
            with patch.object(helper, "optional_import", side_effect=AssertionError("must not import")):
                with self.assertRaises(helper.HelperError) as error:
                    helper.transcribe(request, Path(directory), stack)
                self.assertEqual(error.exception.code, "model_not_provisioned")
                with self.assertRaises(helper.HelperError) as error:
                    helper.classify(request, Path(directory), stack)
                self.assertEqual(error.exception.code, "model_not_provisioned")

    def test_replay_chat_sorts_and_deduplicates_on_disk(self):
        upstream = [
            {"message_id": "later", "time_in_seconds": 2, "author": {"id": "a"}, "message": "later"},
            {"message_id": "earlier", "time_in_seconds": 1, "author": {"id": "b"}, "message": "earlier"},
            {"message_id": "later", "time_in_seconds": 2, "author": {"id": "a"}, "message": "duplicate"},
            {"message_id": "preroll", "time_in_seconds": -1},
            {"message_id": "at-end", "time_in_seconds": 3},
            {"message_id": "after-end", "time_in_seconds": 4},
        ]
        def adapter(_url, store, _directory, _stack):
            for index, message in enumerate(upstream):
                store.add(helper.normalize_chat(message, index))
        with tempfile.TemporaryDirectory() as directory, contextlib.ExitStack() as stack, \
                patch.dict(helper.CHAT_ADAPTERS, {"twitch": adapter}):
            result = helper.download_chat({"url": "https://www.twitch.tv/videos/123", "limit": 6, "duration_ms": 3000}, Path(directory), stack)
            self.assertEqual([row["id"] for row in result["chat"]], ["earlier", "later"])
            self.assertEqual((result["duplicate_messages"], result["skipped_without_source_time"]), (1, 1))
            self.assertTrue(result["limited"])
            self.assertEqual(result["skipped_outside_source"], 2)

    def test_empty_replay_results_keep_availability_and_skip_counts(self):
        for upstream, availability in [([], "empty_or_unavailable"),
                                       ([{"time_in_seconds": 4}], "outside_source"),
                                       ([{"message": "no source time"}], "no_source_time")]:
            with self.subTest(availability=availability), tempfile.TemporaryDirectory() as directory, \
                    contextlib.ExitStack() as stack:
                def adapter(_url, store, _directory, _stack):
                    for index, message in enumerate(upstream):
                        store.add(helper.normalize_chat(message, index))
                with patch.dict(helper.CHAT_ADAPTERS, {"twitch": adapter}):
                    result = helper.download_chat({"url": "https://www.twitch.tv/videos/123", "duration_ms": 3000},
                                                  Path(directory), stack)
                self.assertEqual(result["message_count"], 0)
                self.assertEqual(result["availability"], availability)
                self.assertEqual(result["skipped_outside_source"], int(availability == "outside_source"))
                self.assertEqual(result["skipped_without_source_time"], int(availability == "no_source_time"))

    def test_replay_complete_record_keeps_terminal_metadata(self):
        data = dict(chat=[], availability="outside_source", message_count=0, skipped_outside_source=12,
                    skipped_without_source_time=3, duplicate_messages=2, limited=True)
        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            request = directory / "request.json"
            request.write_text(json.dumps(dict(format_version=1, source_id="fixture", output_dir=str(directory))))
            diagnostics = io.StringIO()
            with patch.dict(helper.OPERATIONS, {"download-chat": lambda *_: data}), \
                    patch.object(helper, "library_diagnostics", contextlib.nullcontext), \
                    patch.object(helper, "DIAGNOSTIC_STREAM", diagnostics), patch.object(signal, "signal"):
                self.assertEqual(helper.main(["download-chat", "--request", str(request), "--output", str(directory / "result.json")]), 0)
            terminal = json.loads(diagnostics.getvalue().splitlines()[-1])
            self.assertEqual(terminal["event"], "complete")
            self.assertEqual(terminal["availability"], "outside_source")
            self.assertEqual(terminal["skipped_outside_source"], 12)
            self.assertIn("12 outside the source", terminal["message"])
            self.assertTrue(terminal["limited"])

    def test_vod_adapter_uses_fixed_output_and_argument_arrays(self):
        args_seen = []

        def run(args):
            args_seen.extend(args)
            template = Path(args[args.index("--output") + 1])
            source = template.parent / "source.mp4"
            source.write_bytes(b"mock video")
            (source.parent / "source.info.json").write_text(json.dumps({"id": "123", "duration": 3.25, "title": "Provider title"}))
            return [str(source)]

        with tempfile.TemporaryDirectory() as directory, contextlib.ExitStack() as stack, \
                patch.object(helper, "optional_import"), patch.object(helper, "require_program", return_value="ffmpeg"), \
                patch.object(helper, "probe_metadata", return_value={"format": {"format_name": "mov,mp4", "start_time": "5", "duration": "3.25"}, "streams": [{"codec_type": "video", "codec_name": "h264", "pix_fmt": "yuv420p"}, {"codec_type": "audio", "codec_name": "aac"}]}), \
                patch.object(helper, "run_download", side_effect=run):
            result = helper.download_vod({"url": "https://www.twitch.tv/videos/123"}, Path(directory), stack)
            self.assertEqual(result["duration_ms"], 3250)
            self.assertEqual(Path(result["media_path"]), Path(directory) / "media/source.mp4")
            self.assertTrue(Path(result["media_path"]).is_file())
            self.assertIn("--ignore-config", args_seen)
            self.assertEqual(args_seen[args_seen.index("--match-filter") + 1], "!is_live")
            self.assertEqual(args_seen[args_seen.index("--format") + 1], helper.VOD_FORMAT)
            self.assertEqual(args_seen[args_seen.index("--merge-output-format") + 1], "mp4/mkv")
            self.assertEqual(args_seen[-2:], ["--", "https://www.twitch.tv/videos/123"])
            self.assertFalse(result["playback_proxy"])

    def test_vod_fallback_keeps_original_and_runs_managed_proxy_arguments(self):
        args_seen = []

        def run(args):
            template = Path(args[args.index("--output") + 1])
            source = template.parent / "source.webm"
            source.write_bytes(b"mock original")
            (source.parent / "source.info.json").write_text(json.dumps({"id": "123", "duration": 4}))
            return [str(source)]

        def probe(path):
            compatible = path.suffix == ".mp4"
            return {"format": {"format_name": "mov,mp4" if compatible else "matroska,webm", "start_time": "0" if compatible else "5", "duration": "4" if compatible else "9"},
                    "streams": [{"codec_type": "video", "codec_name": "h264" if compatible else "vp9", "pix_fmt": "yuv420p"},
                                {"codec_type": "audio", "codec_name": "aac" if compatible else "opus"}]}

        class Process:
            stdout = io.BytesIO(b"out_time_us=2000000\nprogress=end\n")
            stderr = io.BytesIO()

            def wait(self):
                return 0

        def start(args, **kwargs):
            args_seen.extend(args)
            Path(args[-1]).write_bytes(b"mock playback proxy")
            return Process()

        with tempfile.TemporaryDirectory() as directory, contextlib.ExitStack() as stack, \
                patch.object(helper, "optional_import"), patch.object(helper, "require_program", return_value="ffmpeg"), \
                patch.object(helper, "probe_metadata", side_effect=probe), patch.object(helper, "run_download", side_effect=run), \
                patch.object(helper, "start_process", side_effect=start), patch.object(helper, "stop_process"):
            result = helper.download_vod({"url": "https://www.twitch.tv/videos/123"}, Path(directory), stack)
            self.assertTrue(result["playback_proxy"])
            self.assertEqual(Path(result["media_path"]).read_bytes(), b"mock playback proxy")
            self.assertEqual(Path(result["original_media_path"]).read_bytes(), b"mock original")
            self.assertEqual(args_seen[args_seen.index("-c:v") + 1], "libx264")
            self.assertEqual(args_seen[args_seen.index("-c:a") + 1], "aac")
            self.assertEqual(args_seen[args_seen.index("-aac_coder") + 1], "fast")
            self.assertIn("setpts=PTS-(5)/TB", args_seen[args_seen.index("-vf") + 1])
            self.assertIn("atrim=end_sample=192000", args_seen[args_seen.index("-af") + 1])
            self.assertEqual(args_seen[args_seen.index("-t") + 1], "4")
            self.assertNotIn("shell", args_seen)

    def test_small_final_word_frame_tail_is_clamped_and_original_times_remain(self):
        words = helper.timed_words([{"word": "ending", "start": 0.92, "end": 1.04}], 30000, 1000, "nemo")
        self.assertEqual((words[0]["start_ms"], words[0]["end_ms"]), (30920, 31000))
        self.assertEqual(words[0]["model_end_seconds"], "1.04")
        self.assertEqual(words[0]["timestamp_correction"]["original_end_ms"], 31040)
        for values in ([{"word": "gross", "start": 0.92, "end": 1.2}],
                       [{"word": "nonfinal", "start": 0.92, "end": 1.04}, {"word": "after", "start": 1.04, "end": 1.08}]):
            with self.assertRaises(helper.HelperError):
                helper.timed_words(values, 0, 1000, "nemo")

    def test_inference_samples_reject_nonfinite_and_clip_to_unit(self):
        result = helper.inference_samples(struct.pack("<ffff", -2, -0.5, 0.5, 2), FakeNumpy)
        self.assertEqual(result, [-1, -0.5, 0.5, 1])
        for value in (math.inf, -math.inf, math.nan):
            with self.assertRaises(helper.HelperError):
                helper.inference_samples(struct.pack("<f", value), FakeNumpy)


class FakeArray(list):
    def copy(self):
        return FakeArray(self)

    def __getitem__(self, index):
        value = super().__getitem__(index)
        return FakeArray(value) if isinstance(index, slice) else value


class FakeNumpy:
    float32 = "float32"

    @staticmethod
    def frombuffer(raw, dtype):
        return FakeArray(value[0] for value in struct.iter_unpack("<f", raw))

    @staticmethod
    def empty(_size, dtype):
        return FakeArray()

    @staticmethod
    def asarray(values, dtype):
        return FakeArray(values)

    @staticmethod
    def concatenate(values):
        return FakeArray(item for value in values for item in value)


class ModelContractTests(unittest.TestCase):
    def test_cohere_uses_alignment_logits_and_never_fills_missing_word_times(self):
        calls = {}

        class Inputs(dict):
            def to(self, *args, **kwargs):
                return self

        class Processor:
            def apply_transcription_request(self, audio, **kwargs):
                calls["processor"] = kwargs
                return Inputs(attention_mask="mask", audio_chunk_index=[(0, None)])

            def decode(self, sequences, **kwargs):
                self_assert.assertEqual(sequences, "sequences")
                return ["Hello world"]

            def align_word_timestamps(self, texts, logits, mask, **kwargs):
                calls["alignment"] = (texts, logits, mask, kwargs)
                return [{"text": "Hello world", "chunks": [{"text": "Hello", "timestamp": (0.1, 0.4)},
                                                            {"text": "world", "timestamp": (0.5, 0.9)}],
                         "unaligned_words": [], "alignment_error": None}]

        class Model:
            config = SimpleNamespace(_commit_hash="model-revision")
            device = "cpu"
            dtype = "float32"

            def eval(self):
                return self

            def generate(self, **kwargs):
                calls["generation"] = kwargs
                return SimpleNamespace(sequences="sequences", alignment_logits="logits")

        self_assert = self
        processor = Processor()
        load_options = []

        def load(value, **kwargs):
            load_options.append(kwargs)
            return processor if len(load_options) == 1 else Model()

        transformers = SimpleNamespace(AutoProcessor=SimpleNamespace(from_pretrained=load),
                                       AutoModelForSpeechSeq2Seq=SimpleNamespace(from_pretrained=load), __version__="test")
        modules = {"transformers": transformers, "numpy": FakeNumpy,
                   "torch": SimpleNamespace(inference_mode=contextlib.nullcontext)}
        with tempfile.TemporaryDirectory() as directory, contextlib.ExitStack() as stack:
            source = Path(directory) / "source.wav"
            source.touch()
            request = {"input_path": str(source), "model": "cohere-transcribe-2.0-nano", "language": "en"}
            with patch.object(helper, "optional_import", side_effect=lambda name, _extra: modules[name]), \
                    patch.object(helper, "pcm_chunks", return_value=iter([bytes(16000 * 4), bytes(16000 * 4)])):
                result = helper.transcribe(request, Path(directory), stack)
            spans = list(result["spans"])
            self.assertEqual(spans[1]["words"][0]["start_ms"], 1100)
            self.assertTrue(all(value["local_files_only"] for value in load_options))
            self.assertTrue(calls["generation"]["return_alignment_logits"])
            self.assertEqual(calls["alignment"][1:3], ("logits", "mask"))
            self.assertEqual(result["provenance"]["revision"], "model-revision")

    def test_nemo_uses_upstream_word_timestamps(self):
        model = SimpleNamespace(eval=lambda: None)
        model.to = lambda _device: model

        def transcribe(paths, timestamps):
            self.assertTrue(timestamps)
            self.assertTrue(Path(paths[0]).is_file())
            return [SimpleNamespace(text="Hello", timestamp={"word": [{"word": "Hello", "start": 0.12, "end": 0.75}]})]

        model.transcribe = transcribe
        nemo = SimpleNamespace(models=SimpleNamespace(ASRModel=SimpleNamespace(restore_from=lambda *a, **k: model)))
        modules = {"nemo.collections.asr": nemo, "torch": SimpleNamespace(inference_mode=contextlib.nullcontext)}
        with tempfile.TemporaryDirectory() as directory, contextlib.ExitStack() as stack:
            source = Path(directory) / "source.wav"
            source.touch()
            model_path = Path(directory) / "model.nemo"
            model_path.touch()
            with patch.object(helper, "optional_import", side_effect=lambda name, _extra: modules[name]), \
                    patch.object(helper.importlib.metadata, "version", return_value="test"), \
                    patch.object(helper, "pcm_chunks", return_value=iter([bytes(16000 * 2)])):
                result = helper.transcribe({"input_path": str(source), "model_path": str(model_path)}, Path(directory), stack)
            word = list(result["spans"])[0]["words"][0]
            self.assertEqual((word["start_ms"], word["end_ms"]), (120, 750))

    def test_yamnet_chunk_origins_and_unknown_state(self):
        sizes = []

        class Model:
            def class_map_path(self):
                return SimpleNamespace(numpy=lambda: "unused.csv")

            def __call__(self, audio):
                sizes.append(len(audio))
                rows = [[0.8, 0.7] if index == 0 else [0.1, 0.2] for index in range(math.ceil(len(audio) / 7680))]
                return SimpleNamespace(numpy=lambda: rows), None, None

        tf = SimpleNamespace(__version__="test", io=SimpleNamespace(gfile=SimpleNamespace(
            GFile=lambda _path: io.StringIO("index,mid,display_name\n0,/a,Speech\n1,/b,Music\n"))))
        modules = {"tensorflow": tf, "tensorflow_hub": SimpleNamespace(load=lambda _path: Model()), "numpy": FakeNumpy}
        with tempfile.TemporaryDirectory() as directory, contextlib.ExitStack() as stack:
            source = Path(directory) / "source.wav"
            source.touch()
            saved_model = Path(directory) / "saved_model"
            saved_model.mkdir()
            chunk = bytes(48 * 16000 * 4)
            with patch.object(helper, "optional_import", side_effect=lambda name, _extra: modules[name]), \
                    patch.object(helper, "pcm_chunks", return_value=iter([chunk, chunk, bytes(16000 * 4)])):
                result = helper.classify({"input_path": str(source), "model_path": str(saved_model)}, Path(directory), stack)
            bands = list(result["bands"])
            self.assertEqual(result["duration_ms"], 97000)
            self.assertLessEqual(max(sizes), 48 * 16000 + 15600)
            self.assertEqual({band["class_name"] for band in bands[:2]}, {"Speech", "Music"})
            self.assertTrue(any(band["class_name"] == "Unknown" for band in bands))
            starts = sorted({band["start_ms"] for band in bands})
            self.assertEqual(starts, list(range(0, 97000, 480)))

    def test_yamnet_skips_a_submillisecond_zero_width_band(self):
        class Model:
            def class_map_path(self):
                return SimpleNamespace(numpy=lambda: "unused.csv")

            def __call__(self, audio):
                return SimpleNamespace(numpy=lambda: [[0.8]]), None, None

        tf = SimpleNamespace(__version__="test", io=SimpleNamespace(gfile=SimpleNamespace(
            GFile=lambda _path: io.StringIO("index,mid,display_name\n0,/a,Speech\n"))))
        modules = {"tensorflow": tf, "tensorflow_hub": SimpleNamespace(load=lambda _path: Model()), "numpy": FakeNumpy}
        with tempfile.TemporaryDirectory() as directory, contextlib.ExitStack() as stack:
            source = Path(directory) / "source.wav"
            source.touch()
            model_path = Path(directory) / "saved_model"
            model_path.mkdir()
            with patch.object(helper, "optional_import", side_effect=lambda name, _extra: modules[name]), \
                    patch.object(helper, "pcm_chunks", return_value=iter([bytes(4)])):
                result = helper.classify({"input_path": str(source), "model_path": str(model_path)}, Path(directory), stack)
            self.assertEqual(list(result["bands"]), [])


@unittest.skipUnless(os.name != "nt", "Unix process groups required")
class CancellationTests(unittest.TestCase):
    def test_forced_owner_group_kill_reaches_blocked_helper_descendants(self):
        child_code = """
import json,os,signal,subprocess,sys,time
signal.signal(signal.SIGTERM, signal.SIG_IGN)
grandchild=subprocess.Popen([sys.executable,'-c','import time; time.sleep(30)'])
print(json.dumps({'pids':[os.getppid(),os.getpid(),grandchild.pid],
                  'groups':[os.getpgid(os.getppid()),os.getpgrp(),os.getpgid(grandchild.pid)]}),flush=True)
time.sleep(30)
"""
        script = """
import cliptit_helper as helper
import signal,sys,time
signal.signal(signal.SIGTERM,signal.SIG_IGN)
helper.start_process([sys.executable,'-c',sys.argv[1]])
time.sleep(30)
"""
        owner = subprocess.Popen([sys.executable, "-c", script, child_code], cwd=Path(helper.__file__).parent,
                                 start_new_session=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        groups = [owner.pid]
        killed_groups = set()
        try:
            readiness = json.loads(owner.stdout.readline())
            groups.extend(readiness["groups"])
            self.assertEqual(readiness["groups"], [owner.pid] * 3)
            os.killpg(owner.pid, signal.SIGKILL)
            killed_groups.add(owner.pid)
            # Descendants inherit these pipes. EOF proves the kill reached all
            # of them, even when the helper ignores graceful cancellation.
            owner.communicate(timeout=3)
            self.assertLess(owner.returncode, 0)
        finally:
            # Do not signal the group again after the successful kill. macOS
            # CI can return EPERM when signaling an already-killed group.
            for group in set(groups) - killed_groups:
                if group != os.getpgrp():
                    with contextlib.suppress(ProcessLookupError):
                        os.killpg(group, signal.SIGKILL)
            owner.wait(timeout=3)

    def test_graceful_cleanup_stops_provider_and_grandchild(self):
        script = """
import json,subprocess,sys,time
child=subprocess.Popen([sys.executable,'-c','import time; time.sleep(30)'])
print(json.dumps({'child':child.pid}),flush=True)
time.sleep(30)
"""
        process = helper.start_process([sys.executable, "-c", script], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        try:
            json.loads(process.stdout.readline())
            helper.stop_process(process)
            process.communicate(timeout=3)
            self.assertIsNotNone(process.returncode)
        finally:
            helper.stop_process(process)
            process.stdout.close()
            process.stderr.close()


class ProxyProgressTests(unittest.TestCase):
    def test_stalled_proxy_is_stopped_with_silent_repeated_or_closed_stdout(self):
        scripts = (
            "import time; time.sleep(30)",
            "import time\nwhile True:\n print('out_time_us=0',flush=True)\n time.sleep(.02)",
            "import os,time; os.close(1); time.sleep(30)",
        )
        for script in scripts:
            with self.subTest(script=script), tempfile.TemporaryDirectory() as directory:
                children = []
                real_start = helper.start_process

                def start(_args, **kwargs):
                    child = real_start([sys.executable, "-c", script], **kwargs)
                    children.append(child)
                    return child

                started = time.monotonic()
                with patch.object(helper, "require_program", return_value="ffmpeg"), \
                        patch.object(helper, "start_process", side_effect=start), \
                        patch.object(helper, "PROXY_STALL_SECONDS", 0.15), \
                        patch.object(helper, "DIAGNOSTIC_STREAM", io.StringIO()):
                    with self.assertRaises(helper.HelperError) as raised:
                        helper.create_playback_proxy(Path(directory) / "input", Path(directory) / "output",
                                                     {"streams": [{"codec_type": "video"}]}, helper.Decimal(0), 1000)
                self.assertEqual(raised.exception.code, "proxy_stalled")
                self.assertLess(time.monotonic() - started, 3)
                self.assertIsNotNone(children[0].poll())
                self.assertNotIn(children[0], helper.ACTIVE_PROCESSES)

    def test_advancing_frames_keep_a_slow_proxy_alive_before_first_muxed_packet(self):
        real_start = helper.start_process
        script = "import time\nfor i in range(8):\n print(f'frame={i}',flush=True)\n time.sleep(.04)"
        with tempfile.TemporaryDirectory() as directory, \
                patch.object(helper, "require_program", return_value="ffmpeg"), \
                patch.object(helper, "start_process", side_effect=lambda _args, **kwargs: real_start([sys.executable, "-c", script], **kwargs)), \
                patch.object(helper, "PROXY_STALL_SECONDS", 0.2), \
                patch.object(helper, "DIAGNOSTIC_STREAM", io.StringIO()):
            helper.create_playback_proxy(Path(directory) / "input", Path(directory) / "output",
                                         {"streams": [{"codec_type": "video"}]}, helper.Decimal(0), 1000)


@unittest.skipUnless(shutil.which("ffmpeg") and shutil.which("ffprobe"), "ffmpeg and ffprobe required")
class FfmpegSmokeTests(unittest.TestCase):
    def test_local_mkv_and_webm_imports_prepare_durable_playback_proxies(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for suffix, video, audio in (("mkv", "libx264", "aac"), ("webm", "libvpx-vp9", "libopus")):
                with self.subTest(container=suffix), contextlib.ExitStack() as stack:
                    source = root / f"local recording.{suffix}"
                    args = ["ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i",
                            "testsrc2=s=32x32:r=10:d=4", "-itsoffset", "1", "-f", "lavfi", "-i",
                            "sine=frequency=440:sample_rate=48000:duration=2", "-map", "0:v", "-map", "1:a",
                            "-c:v", video, "-c:a", audio, "-output_ts_offset", "5", str(source)]
                    subprocess.run(args, check=True)
                    original = source.read_bytes()
                    job = root / f"job-{suffix}"
                    job.mkdir()
                    result = helper.probe_media({"input_path": str(source)}, job, stack)
                    proxy = Path(result["media_path"])
                    self.assertTrue(result["playback_proxy"])
                    self.assertEqual(result["original_media_path"], str(source.resolve()))
                    self.assertEqual(source.read_bytes(), original)
                    self.assertTrue(helper.native_playable(proxy, helper.probe_metadata(proxy)))
                    self.assertLessEqual(abs(result["duration_ms"] - result["original_duration_ms"]), 100)
                    self.assertEqual(float(result["source_start_seconds"]), 0)
                    peaks = list(helper.waveform({"input_path": str(proxy)}, job, stack)["peaks"])
                    self.assertTrue(all(peak["rms"] < 0.0001 for peak in peaks[:9]))
                    self.assertTrue(all(peak["rms"] > 0.05 for peak in peaks[11:29]))
                # The proxy survives temporary conversion cleanup and project save/reload.
                self.assertTrue(proxy.is_file())
                self.assertFalse(any(job.glob(".playback-*")))

    def test_compatible_local_mp4_uses_the_original_file(self):
        with tempfile.TemporaryDirectory() as directory, contextlib.ExitStack() as stack:
            root = Path(directory)
            source = root / "compatible.mp4"
            subprocess.run(["ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i",
                            "testsrc2=s=32x32:r=10:d=1", "-c:v", "libx264", "-pix_fmt", "yuv420p", str(source)], check=True)
            with patch.object(helper, "create_playback_proxy", side_effect=AssertionError("must not convert")):
                result = helper.probe_media({"input_path": str(source)}, root, stack)
            self.assertEqual(result["media_path"], str(source.resolve()))
            self.assertFalse(result["playback_proxy"])

    def test_leading_video_offset_mp4_in_spaced_path_preserves_original(self):
        with tempfile.TemporaryDirectory() as directory, contextlib.ExitStack() as stack:
            spaced = Path(directory) / "Application Support" / "cliptit-studio" / "media"
            spaced.mkdir(parents=True)
            source = spaced / "source.mp4"
            subprocess.run(["ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error",
                            "-itsoffset", "0.016", "-f", "lavfi", "-i", "testsrc2=s=64x64:r=60:d=2",
                            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=2",
                            "-map", "1:a", "-map", "0:v", "-fps_mode:v", "passthrough",
                            "-c:v", "libx264", "-pix_fmt", "yuv420p",
                            "-c:a", "aac", "-aac_coder", "fast", str(source)], check=True)
            metadata = helper.probe_metadata(source)
            videos = [stream for stream in metadata["streams"] if stream["codec_type"] == "video"]
            self.assertGreater(float(videos[0]["start_time"]), 0.0)
            with patch.object(helper, "create_playback_proxy", side_effect=AssertionError("must not transcode compatible MP4")):
                result = helper.probe_media({"input_path": str(source)}, spaced, stack)
            self.assertEqual(result["media_path"], str(source.resolve()))
            self.assertFalse(result["playback_proxy"])
            self.assertEqual(result["source_start_seconds"], "0.000000")

    def test_failed_local_conversion_keeps_original_and_publishes_no_proxy(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / "recording.mkv"
            source.write_bytes(b"original recording")
            metadata = {"format": {"format_name": "matroska", "duration": "4"},
                        "streams": [{"codec_type": "video", "codec_name": "h264"}]}

            def fail(_source, output, *_args):
                output.write_bytes(b"incomplete proxy")
                raise helper.HelperError("proxy_failed", "conversion failed")

            with contextlib.ExitStack() as stack, patch.object(helper, "probe_metadata", return_value=metadata), \
                    patch.object(helper, "create_playback_proxy", side_effect=fail):
                with self.assertRaises(helper.HelperError):
                    helper.probe_media({"input_path": str(source)}, root, stack)
            self.assertEqual(source.read_bytes(), b"original recording")
            self.assertFalse((root / "media/playback-proxy.mp4").exists())
            self.assertFalse(any(root.glob(".playback-*")))

    def test_real_playback_proxy_is_h264_aac_and_keeps_source_clock(self):
        with tempfile.TemporaryDirectory() as directory, contextlib.ExitStack() as stack:
            root = Path(directory)
            source = root / "fallback.webm"
            proxy = root / "playback.mp4"
            subprocess.run(["ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i",
                            "color=c=black:s=16x16:r=10:d=4", "-itsoffset", "1", "-f", "lavfi", "-i",
                            "sine=frequency=440:sample_rate=48000:duration=2", "-map", "0:v", "-map", "1:a",
                            "-c:v", "libvpx-vp9", "-deadline", "realtime", "-c:a", "libopus",
                            "-output_ts_offset", "5", str(source)], check=True)
            metadata = helper.probe_metadata(source)
            origin, duration_ms = helper.source_timeline(metadata)
            self.assertEqual(duration_ms, 4000)
            self.assertFalse(helper.native_playable(source, metadata))
            with patch.object(helper, "PROXY_STALL_SECONDS", 10):
                helper.create_playback_proxy(source, proxy, metadata, origin, duration_ms)
            proxy_metadata = helper.probe_metadata(proxy)
            self.assertTrue(helper.native_playable(proxy, proxy_metadata))
            self.assertEqual(helper.source_timeline(proxy_metadata)[1], duration_ms)
            # A tail index avoids a whole-file faststart rewrite after encoding.
            atoms = []
            with proxy.open("rb") as media:
                while header := media.read(8):
                    size, kind = struct.unpack(">I4s", header)
                    if size == 1:
                        size = struct.unpack(">Q", media.read(8))[0]
                        header_size = 16
                    else:
                        header_size = 8
                    self.assertGreaterEqual(size, header_size)
                    atoms.append(kind)
                    media.seek(size - header_size, os.SEEK_CUR)
            self.assertLess(atoms.index(b"mdat"), atoms.index(b"moov"))
            result = helper.waveform({"input_path": str(proxy)}, root, stack)
            peaks = list(result["peaks"])
            self.assertTrue(all(peak["rms"] < 0.0001 for peak in peaks[:9]))
            self.assertTrue(all(peak["rms"] > 0.05 for peak in peaks[11:29]))
            self.assertTrue(all(peak["rms"] < 0.0001 for peak in peaks[32:]))

    def test_real_proxy_encodes_mono_silence_and_noise_without_aac_rate_control_loop(self):
        signals = {
            "silent-intro": r"aevalsrc=if(between(t\,1\,3)\,0.125*sin(2*PI*440*t)\,0):s=48000:d=4",
            "pink-noise": "anoisesrc=color=pink:seed=1:sample_rate=48000:duration=4",
        }
        for name, audio in signals.items():
            with self.subTest(signal=name), tempfile.TemporaryDirectory() as directory, contextlib.ExitStack() as stack:
                root = Path(directory)
                source, proxy = root / "source.mkv", root / "proxy.mp4"
                subprocess.run(["ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i",
                                "color=c=black:s=16x16:r=10:d=4", "-f", "lavfi", "-i", audio,
                                "-c:v", "libx264", "-c:a", "pcm_s16le", "-ac", "1", str(source)], check=True, timeout=10)
                metadata = helper.probe_metadata(source)
                origin, duration_ms = helper.source_timeline(metadata)
                with patch.object(helper, "PROXY_STALL_SECONDS", 10):
                    helper.create_playback_proxy(source, proxy, metadata, origin, duration_ms)
                self.assertTrue(helper.native_playable(proxy, helper.probe_metadata(proxy)))
                peaks = list(helper.waveform({"input_path": str(proxy)}, root, stack)["peaks"])
                self.assertTrue(all(peak["rms"] > 0.01 for peak in peaks[11:29]))
                if name == "silent-intro":
                    self.assertTrue(all(peak["rms"] < 0.0001 for peak in peaks[:9]))
                    self.assertTrue(all(peak["rms"] < 0.0001 for peak in peaks[32:]))

    def test_source_clock_keeps_audio_offset_and_normalizes_container_origin(self):
        with tempfile.TemporaryDirectory() as directory, contextlib.ExitStack() as stack:
            root = Path(directory)
            for suffix in ("mp4", "ts"):
                for container_shift in (0, 5):
                    with self.subTest(container=suffix, shift=container_shift):
                        source = root / f"offset-{container_shift}.{suffix}"
                        subprocess.run(["ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i",
                                        "color=c=black:s=16x16:r=10:d=4", "-itsoffset", "1", "-f", "lavfi", "-i",
                                        "sine=frequency=440:sample_rate=16000:duration=2", "-map", "0:v", "-map", "1:a",
                                        "-c:v", "libx264", "-c:a", "aac", "-output_ts_offset", str(container_shift), str(source)], check=True)
                        request = {"input_path": str(source), "bucket_ms": 100}
                        job = root / f"probe-{suffix}-{container_shift}"
                        job.mkdir()
                        media = helper.probe_media(request, job, stack)
                        result = helper.waveform(request, root, stack)
                        peaks = list(result["peaks"])
                        self.assertEqual((media["duration_ms"], result["duration_ms"]), (4000, 4000))
                        self.assertEqual(len(peaks), 40)
                        self.assertTrue(all(peak["rms"] < 0.0001 for peak in peaks[:9]))
                        self.assertTrue(all(peak["rms"] > 0.05 for peak in peaks[11:29]))
                        self.assertTrue(all(peak["rms"] < 0.0001 for peak in peaks[32:]))
                        if suffix == "ts" or container_shift:
                            self.assertGreater(float(media["original_source_start_seconds"]), 0)

    def test_source_clock_preserves_an_internal_timestamp_gap(self):
        with tempfile.TemporaryDirectory() as directory, contextlib.ExitStack() as stack:
            root = Path(directory)
            source = root / "gap.mkv"
            subprocess.run(["ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i",
                            "sine=frequency=440:sample_rate=16000:duration=3", "-af", r"aselect=not(between(t\,1\,2))",
                            "-c:a", "pcm_s16le", str(source)], check=True)
            result = helper.waveform({"input_path": str(source)}, root, stack)
            peaks = list(result["peaks"])
            self.assertEqual(result["duration_ms"], 3000)
            self.assertTrue(all(peak["rms"] > 0.05 for peak in peaks[:9]))
            self.assertTrue(all(peak["rms"] < 0.0001 for peak in peaks[11:19]))
            self.assertTrue(all(peak["rms"] > 0.05 for peak in peaks[21:29]))

    def test_real_probe_waveform_and_protocol(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / "generated demo $(literal).wav"
            subprocess.run(["ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i",
                            "sine=frequency=440:sample_rate=16000:duration=3", "-c:a", "pcm_s16le", str(source)], check=True)
            request = root / "request.json"
            request.write_text(json.dumps({"format_version": 1, "source_id": "test-source", "input_path": str(source),
                                           "output_dir": str(root), "bucket_ms": 100}))
            for operation in ("probe-media", "waveform"):
                with self.subTest(operation=operation):
                    output = root / (operation + ".json")
                    process = subprocess.run([sys.executable, str(Path(helper.__file__)), operation, "--request", str(request),
                                              "--output", str(output)], capture_output=True, text=True)
                    self.assertEqual(process.returncode, 0, process.stderr)
                    self.assertEqual(process.stdout, "")
                    for line in process.stderr.splitlines():
                        self.assertEqual(json.loads(line)["format_version"], 1)
                    result = json.loads(output.read_text())
                    self.assertEqual(result["source_id"], "test-source")
                    self.assertEqual(result["data"]["duration_ms"], 3000)
                    if operation == "waveform":
                        peaks = result["data"]["peaks"]
                        self.assertEqual(len(peaks), 30)
                        self.assertEqual((peaks[0]["start_ms"], peaks[-1]["end_ms"]), (0, 3000))
                        self.assertAlmostEqual(peaks[0]["rms"], 0.125 / math.sqrt(2), places=4)

    def test_cli_error_is_json_and_nonzero(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            request = root / "request.json"
            request.write_text(json.dumps({"format_version": 1, "source_id": "test", "output_dir": str(root),
                                           "url": "file:///etc/passwd"}))
            output = root / "error.json"
            result = subprocess.run([sys.executable, str(Path(helper.__file__)), "download-vod", "--request", str(request),
                                     "--output", str(output)], capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(result.stdout, "")
            self.assertEqual(json.loads(output.read_text())["error"]["code"], "invalid_url")
            self.assertTrue(all(json.loads(line) for line in result.stderr.splitlines()))


if __name__ == "__main__":
    unittest.main()
