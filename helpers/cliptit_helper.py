#!/usr/bin/env python3
"""Optional, explicit-operation media adapters. No inference runs on import."""

from __future__ import annotations

import argparse
import array
import contextlib
import csv
import importlib
import importlib.metadata
import importlib.util
import io
import json
import math
import os
from pathlib import Path
import re
import shutil
import signal
import sqlite3
import struct
import subprocess
import sys
import tempfile
import threading
import time
import wave
from collections import deque
from dataclasses import dataclass, field
from decimal import Decimal, InvalidOperation, ROUND_HALF_UP
from typing import Any, BinaryIO, Iterator, TextIO
from urllib.parse import parse_qs, urlsplit

FORMAT_VERSION = 1
SAMPLE_RATE = 16000
MAX_REQUEST_BYTES = 1024 * 1024
PROXY_STALL_SECONDS = 120
MODEL_IDS = {
    "parakeet-v3": "nvidia/parakeet-tdt-0.6b-v3",
    "cohere-transcribe-2": "CohereLabs/cohere-transcribe-2.0",
    "cohere-transcribe-2-nano": "CohereLabs/cohere-transcribe-2.0-nano",
}
MODEL_ALIASES = {
    "parakeet-tdt-0.6b-v3": "parakeet-v3",
    "cohere-transcribe-2.0": "cohere-transcribe-2",
    "cohere-transcribe-2.0-nano": "cohere-transcribe-2-nano",
    **{model_id: name for name, model_id in MODEL_IDS.items()},
}
KINDS = {
    "probe-media": "media",
    "download-vod": "media",
    "download-chat": "chat",
    "waveform": "waveform",
    "transcribe": "transcript",
    "classify": "classifications",
}
ACTIVE_PROCESSES: set[subprocess.Popen] = set()
CANCEL_REQUESTED = threading.Event()
DIAGNOSTIC_STREAM = sys.stderr
DIAGNOSTIC_LOCK = threading.RLock()
TIMESTAMP_TAIL_TOLERANCE_MS = {"nemo": 80, "cohere": 10}
VOD_FORMAT = ("bv[vcodec^=avc1][ext=mp4]+ba[acodec^=mp4a][ext=m4a]/"
              "b[vcodec^=avc1][acodec^=mp4a][ext=mp4]/bv*+ba/b")
DOWNLOADS_INSTALL = "python -m pip install './helpers[downloads]'"
MIN_YT_DLP_VERSION = "2026.12.6"
CHAT_DOWNLOADER_VERSION = "0.2.8"
CHAT_REQUEST_TIMEOUT_SECONDS = 20
CHAT_RETRY_ATTEMPTS = 2
CHAT_RETRY_WAIT_SECONDS = 1
CHAT_PROGRESS_INTERVAL = 1000
YOUTUBE_CHAT_RENDERERS = ("liveChatTextMessageRenderer", "liveChatPaidMessageRenderer")
TWITCH_UNAVAILABLE_ERRORS = ("VideoUnavailable", "VideoNotFound", "NoChatReplay", "ChatDisabled", "LoginRequired",
                             "VideoUnplayable")


class HelperError(Exception):
    def __init__(self, code: str, message: str, details: str | None = None):
        super().__init__(message)
        self.code = code
        self.message = message
        self.details = details


def emit(event: str, **fields: Any) -> None:
    record = {"format_version": FORMAT_VERSION, "helper": "ClipTit helper", "event": event}
    record.update(fields)
    with DIAGNOSTIC_LOCK:
        print(json.dumps(record, ensure_ascii=True, allow_nan=False), file=DIAGNOSTIC_STREAM, flush=True)


class DiagnosticWriter(io.TextIOBase):
    """Convert Python library logs into bounded protocol records."""

    def write(self, text: str) -> int:
        for line in text.splitlines():
            if line.strip():
                emit("diagnostic", message=line[:2048])
        return len(text)

    def flush(self) -> None:
        pass


@contextlib.contextmanager
def library_diagnostics():
    """Capture Python and native library output without leaking non-JSON logs."""
    # TensorFlow and PyTorch can write directly to fd 1/2. A drain thread wraps
    # those lines; the protocol writer keeps a separate copy of the original fd.
    global DIAGNOSTIC_STREAM
    saved_stdout = os.dup(1)
    saved_stderr = os.dup(2)
    read_fd, write_fd = os.pipe()
    original_stream = DIAGNOSTIC_STREAM
    protocol_stream = os.fdopen(os.dup(saved_stderr), "w", encoding="utf-8", buffering=1)
    DIAGNOSTIC_STREAM = protocol_stream

    def drain():
        with os.fdopen(read_fd, "rb") as lines:
            while line := lines.readline(2048):
                message = line.decode("utf-8", errors="replace").strip()
                if message:
                    emit("diagnostic", message=message)

    thread = threading.Thread(target=drain, daemon=True)
    thread.start()
    try:
        os.dup2(write_fd, 1)
        os.dup2(write_fd, 2)
        os.close(write_fd)
        logger = DiagnosticWriter()
        with contextlib.redirect_stdout(logger), contextlib.redirect_stderr(logger):
            yield
    finally:
        os.dup2(saved_stdout, 1)
        os.dup2(saved_stderr, 2)
        os.close(saved_stdout)
        os.close(saved_stderr)
        thread.join(timeout=2)
        DIAGNOSTIC_STREAM = original_stream
        protocol_stream.close()


def optional_import(module: str, extra: str):
    try:
        return importlib.import_module(module)
    except ImportError as exc:
        raise HelperError(
            "missing_dependency",
            f"Install the optional {extra} dependencies in a compatible Python environment.",
            f"python -m pip install './helpers[{extra}]'; import failed: {exc}",
        ) from exc


def require_program(name: str) -> str:
    value = shutil.which(name)
    if not value:
        raise HelperError("missing_program", f"Install {name} and put it on PATH.")
    return value


def strict_int(value: Any, name: str, minimum: int, maximum: int) -> int:
    if isinstance(value, bool) or not isinstance(value, int) or not minimum <= value <= maximum:
        raise HelperError("invalid_request", f"{name} must be an integer from {minimum} to {maximum}.")
    return value


def seconds_to_ms(value: Any) -> int:
    try:
        seconds = Decimal(str(value))
    except (InvalidOperation, ValueError) as exc:
        raise HelperError("invalid_timestamp", "The provider returned an invalid timestamp.") from exc
    if not seconds.is_finite() or seconds < 0:
        raise HelperError("invalid_timestamp", "Timestamps must be finite and nonnegative.")
    result = int((seconds * 1000).to_integral_value(rounding=ROUND_HALF_UP))
    if result > 2**63 - 1:
        raise HelperError("invalid_timestamp", "The timestamp exceeds the supported source timeline.")
    return result


def local_input(request: dict) -> Path:
    value = request.get("input_path")
    if not isinstance(value, str) or not Path(value).is_absolute():
        raise HelperError("invalid_request", "input_path must be an absolute local file path.")
    path = Path(value).resolve(strict=True)
    if not path.is_file():
        raise HelperError("invalid_request", "input_path must be a regular file.")
    return path


def validate_url(value: Any) -> str:
    if not isinstance(value, str) or len(value) > 4096 or any(ord(c) < 32 for c in value):
        raise HelperError("invalid_url", "Use a YouTube video or Twitch VOD URL.")
    try:
        parsed = urlsplit(value)
        port = parsed.port
    except ValueError as exc:
        raise HelperError("invalid_url", "The URL is malformed.") from exc
    if parsed.scheme not in ("http", "https") or parsed.username or parsed.password or port:
        raise HelperError("invalid_url", "Only HTTP or HTTPS video URLs without credentials or ports are supported.")
    host = (parsed.hostname or "").lower()
    video_id = None
    if host == "youtu.be":
        video_id = parsed.path.strip("/")
    elif host in ("youtube.com", "www.youtube.com", "m.youtube.com", "music.youtube.com"):
        if parsed.path == "/watch":
            video_id = parse_qs(parsed.query).get("v", [None])[0]
        else:
            match = re.fullmatch(r"/(?:live|shorts|embed)/([A-Za-z0-9_-]+)/*", parsed.path)
            if match:
                video_id = match.group(1)
    elif host in ("twitch.tv", "www.twitch.tv", "m.twitch.tv"):
        if re.fullmatch(r"/videos/[0-9]+/*", parsed.path):
            return value
    if isinstance(video_id, str) and re.fullmatch(r"[A-Za-z0-9_-]{11}", video_id):
        return value
    raise HelperError("invalid_url", "Only YouTube video URLs and twitch.tv/videos/<id> replay URLs are supported.")


@dataclass
class JsonArray:
    """Disk-backed array. Audio and large result arrays do not accumulate in RAM."""

    directory: Path
    file: TextIO = field(init=False)
    count: int = 0

    def __post_init__(self):
        self.file = tempfile.TemporaryFile(mode="w+", encoding="utf-8", dir=self.directory)

    def append(self, value: Any) -> None:
        self.file.write(json.dumps(value, ensure_ascii=True, allow_nan=False, separators=(",", ":")) + "\n")
        self.count += 1

    def __iter__(self) -> Iterator[Any]:
        self.file.flush()
        self.file.seek(0)
        for line in self.file:
            yield json.loads(line)

    def close(self) -> None:
        self.file.close()


def new_array(stack: contextlib.ExitStack, directory: Path) -> JsonArray:
    result = JsonArray(directory)
    stack.callback(result.close)
    return result


def write_json(stream: TextIO, value: Any) -> None:
    if isinstance(value, JsonArray):
        stream.write("[")
        value.file.flush()
        value.file.seek(0)
        for index, line in enumerate(value.file):
            if index:
                stream.write(",")
            stream.write(line.strip())
        stream.write("]")
    elif isinstance(value, dict):
        stream.write("{")
        for index, (key, item) in enumerate(value.items()):
            if index:
                stream.write(",")
            stream.write(json.dumps(key) + ":")
            write_json(stream, item)
        stream.write("}")
    elif isinstance(value, (list, tuple)):
        stream.write("[")
        for index, item in enumerate(value):
            if index:
                stream.write(",")
            write_json(stream, item)
        stream.write("]")
    else:
        stream.write(json.dumps(value, ensure_ascii=True, allow_nan=False, separators=(",", ":")))


def atomic_result(output: Path, value: dict) -> None:
    fd, temporary = tempfile.mkstemp(prefix=".result-", suffix=".json", dir=output.parent)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as stream:
            write_json(stream, value)
            stream.write("\n")
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, output)
    finally:
        Path(temporary).unlink(missing_ok=True)


def start_process(args: list[str], **kwargs) -> subprocess.Popen:
    # Rust owns this helper's process group. Keep every descendant in that
    # group so its forced cancellation can reach children during blocked ML.
    process = subprocess.Popen(args, **kwargs)
    ACTIVE_PROCESSES.add(process)
    return process


def stop_process(process: subprocess.Popen) -> None:
    if process.poll() is None:
        descendants = descendant_pids(process.pid)
        try:
            for pid in reversed(descendants):
                with contextlib.suppress(ProcessLookupError):
                    os.kill(pid, signal.SIGTERM)
            process.terminate()
            process.wait(timeout=1)
        except (ProcessLookupError, subprocess.TimeoutExpired):
            if process.poll() is None:
                process.kill()
                process.wait()
        finally:
            for pid in reversed(descendants):
                with contextlib.suppress(ProcessLookupError):
                    os.kill(pid, signal.SIGKILL)
    ACTIVE_PROCESSES.discard(process)


def descendant_pids(parent_pid: int) -> list[int]:
    """Snapshot provider descendants for graceful cleanup of spawned ffmpeg."""
    if os.name == "nt":
        return []  # The owning app supplies the platform process-tree fallback.
    try:
        snapshot = subprocess.run(["ps", "-axo", "pid=,ppid="], capture_output=True, timeout=1, check=True)
        pairs = [tuple(map(int, line.split())) for line in snapshot.stdout.splitlines()]
    except (OSError, ValueError, subprocess.SubprocessError):
        return []
    children: dict[int, list[int]] = {}
    for pid, parent in pairs:
        children.setdefault(parent, []).append(pid)
    result = []
    pending = [parent_pid]
    while pending:
        parent = pending.pop()
        direct = children.get(parent, [])
        result.extend(direct)
        pending.extend(direct)
    return result


def cancel(_number, _frame) -> None:
    # Some provider libraries catch every exception from a network call and retry.
    # The flag lets the next cancellation check stop the operation anyway.
    CANCEL_REQUESTED.set()
    raise HelperError("cancelled", "The media operation was cancelled.")


def check_cancelled() -> None:
    if CANCEL_REQUESTED.is_set():
        raise HelperError("cancelled", "The media operation was cancelled.")


def diagnostic_tail(stream: BinaryIO, limit: int = 16384) -> str:
    stream.seek(0, os.SEEK_END)
    stream.seek(max(0, stream.tell() - limit))
    return stream.read(limit).decode("utf-8", errors="replace")


class BoundedDiagnostics:
    """Drain a child pipe and retain at most four 4096-byte blocks."""

    def __init__(self, stream: BinaryIO):
        self.blocks: deque[bytes] = deque(maxlen=4)

        def drain():
            with stream:
                while block := stream.read(4096):
                    self.blocks.append(block)

        self.thread = threading.Thread(target=drain, daemon=True)
        self.thread.start()

    def text(self) -> str:
        self.thread.join(timeout=1)
        return b"".join(self.blocks).decode("utf-8", errors="replace")


def audio_filters(origin: Decimal, duration_ms: int, sample_rate: int = SAMPLE_RATE) -> str:
    return (f"asetpts=PTS-({format(origin, 'f')})/TB,"
            f"aresample={sample_rate}:async=1:first_pts=0:min_hard_comp=0,"
            f"apad,atrim=end_sample={duration_ms * sample_rate // 1000}")


def pcm_chunks(path: Path, frames_per_chunk: int, sample_format: str = "f32le", duration_ms: int | None = None) -> Iterator[bytes]:
    """Decode on the container-relative source clock with bounded reads."""
    ffmpeg = require_program("ffmpeg")
    metadata = probe_metadata(path)
    origin, probed_duration_ms = source_timeline(metadata)
    duration_ms = (probed_duration_ms if duration_ms is None else
                   strict_int(duration_ms, "duration_ms", 1, (2**63 - 1) // 16))
    if not any(value.get("codec_type") == "audio" for value in metadata.get("streams", [])):
        raise HelperError("missing_audio", "The source has no audio stream.")
    # Keep original PTS before subtracting the container origin. In particular,
    # -start_at_zero can rebase MPEG-TS to the selected audio stream instead.
    # async=1 fills timestamp gaps without soft time stretching. apad and atrim
    # make the final sample count equal the same millisecond clock as the app.
    filters = audio_filters(origin, duration_ms)
    bytes_per_sample = 4 if sample_format == "f32le" else 2
    args = [ffmpeg, "-nostdin", "-hide_banner", "-loglevel", "error", "-copyts", "-protocol_whitelist", "file,pipe",
            "-i", str(path), "-vn", "-sn", "-dn", "-map", "0:a:0", "-af", filters, "-ac", "1", "-ar", str(SAMPLE_RATE),
            "-f", sample_format, "pipe:1"]
    process = start_process(args, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    assert process.stdout is not None and process.stderr is not None
    diagnostics = BoundedDiagnostics(process.stderr)
    try:
        while True:
            remaining = frames_per_chunk * bytes_per_sample
            pieces = bytearray()
            while remaining:
                piece = process.stdout.read(remaining)
                if not piece:
                    break
                pieces.extend(piece)
                remaining -= len(piece)
            if pieces:
                if len(pieces) % bytes_per_sample:
                    raise HelperError("decode_failed", "ffmpeg returned an incomplete audio sample.")
                yield bytes(pieces)
            if remaining:
                break
        return_code = process.wait()
        if return_code:
            raise HelperError("decode_failed", f"ffmpeg exited with code {return_code}.", diagnostics.text())
    finally:
        process.stdout.close()
        stop_process(process)
        diagnostics.thread.join(timeout=0.2)


def normalized_samples(raw: bytes) -> array.array:
    values = array.array("f")
    values.frombytes(raw)
    if sys.byteorder != "little":
        values.byteswap()
    if any(not math.isfinite(value) for value in values):
        raise HelperError("decode_failed", "Decoded audio contains a non-finite sample.")
    for index, value in enumerate(values):
        if value < -1.0 or value > 1.0:
            values[index] = max(-1.0, min(1.0, value))
    return values


def inference_samples(raw: bytes, np):
    return np.asarray(normalized_samples(raw), dtype=np.float32)


def peak_from_samples(values, start_frame: int, sample_rate: int = SAMPLE_RATE) -> dict:
    if not values:
        raise HelperError("empty_audio", "The source contains no audio samples.")
    count = len(values)
    return {
        "start_ms": (start_frame * 1000) // sample_rate,
        "end_ms": ((start_frame + count) * 1000 + sample_rate - 1) // sample_rate,
        "min": min(values), "max": max(values),
        "rms": math.sqrt(math.fsum(value * value for value in values) / count),
        "sample_count": count,
    }


def coarsen_peaks(source: JsonArray, target: JsonArray, factor: int = 10) -> None:
    group = []
    for peak in source:
        group.append(peak)
        if len(group) == factor:
            target.append(merge_peaks(group))
            group.clear()
    if group:
        target.append(merge_peaks(group))


def merge_peaks(group: list[dict]) -> dict:
    count = sum(peak["sample_count"] for peak in group)
    return {
        "start_ms": group[0]["start_ms"], "end_ms": group[-1]["end_ms"],
        "min": min(peak["min"] for peak in group), "max": max(peak["max"] for peak in group),
        "rms": math.sqrt(math.fsum(peak["rms"] ** 2 * peak["sample_count"] for peak in group) / count),
        "sample_count": count,
    }


def waveform(request: dict, directory: Path, stack: contextlib.ExitStack) -> dict:
    path = local_input(request)
    bucket_ms = strict_int(request.get("bucket_ms", 100), "bucket_ms", 10, 60000)
    peaks = new_array(stack, directory)
    frame = 0
    for raw in pcm_chunks(path, SAMPLE_RATE * bucket_ms // 1000, "f32le", request.get("duration_ms")):
        values = normalized_samples(raw)
        peaks.append(peak_from_samples(values, frame))
        frame += len(values)
        if peaks.count % 1000 == 0:
            emit("progress", decoded_ms=frame * 1000 // SAMPLE_RATE)
    if not frame:
        raise HelperError("empty_audio", "The source contains no audio samples.")
    levels = [{"bucket_ms": bucket_ms, "peaks": peaks}]
    current = peaks
    resolution = bucket_ms
    while current.count > 1024:
        reduced = new_array(stack, directory)
        coarsen_peaks(current, reduced)
        resolution *= 10
        levels.append({"bucket_ms": resolution, "peaks": reduced})
        current = reduced
    return {"sample_rate": SAMPLE_RATE, "duration_ms": (frame * 1000 + SAMPLE_RATE - 1) // SAMPLE_RATE,
            "peaks": peaks, "levels": levels, "normalization": "clip_to_unit", "synthetic": False}


class ChatStop(Exception):
    """Internal signal. It ends provider retrieval early without an error."""

    def __init__(self, reason: str):
        super().__init__(reason)
        self.reason = reason


def package_version(name: str) -> str:
    try:
        return importlib.metadata.version(name)
    except importlib.metadata.PackageNotFoundError:
        return "unknown"


def chat_record(message_id: str, author_id: Any, author_name: Any, text: str, time_ms: int,
                source_time_seconds: str) -> dict:
    author = str(author_id or author_name or "unknown")
    return {"id": message_id, "author": author, "author_id": author, "author_name": str(author_name or author),
            "text": text, "time_ms": time_ms, "source_time_seconds": source_time_seconds}


def normalize_chat(message: dict, index: int) -> dict | None:
    """Normalize one chat-downloader message. Twitch uses this adapter."""
    time_seconds = message.get("time_in_seconds")
    if time_seconds is None:
        return None  # Absolute wall-clock timestamps are not source offsets.
    try:
        time_ms = seconds_to_ms(time_seconds)
    except HelperError:
        return None  # Pre-roll messages can have negative source offsets.
    author = message.get("author") or {}
    if not isinstance(author, dict):
        author = {"name": str(author)}
    return chat_record(str(message.get("message_id") or f"chat-{index}"), author.get("id"), author.get("name"),
                       str(message.get("message") or ""), time_ms, str(time_seconds))


class ChatStore:
    """Deduplicate and sort normalized messages in SQLite, so RAM stays bounded."""

    def __init__(self, directory: Path, stack: contextlib.ExitStack, duration_ms: int, limit: int | None):
        database_dir = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix=".chat-", dir=directory)))
        self.database = sqlite3.connect(database_dir / "messages.sqlite")
        stack.callback(self.database.close)
        self.database.execute("CREATE TABLE messages (id TEXT PRIMARY KEY, time_ms INTEGER NOT NULL, value TEXT NOT NULL)")
        self.duration_ms = duration_ms
        self.limit = limit
        self.adapter: dict = {}
        self.provider_messages = 0
        self.skipped = 0
        self.duplicates = 0
        self.outside_source = 0
        self.ignored_actions = 0
        self.stored = 0

    def add(self, message: dict | None) -> None:
        """Count one provider message. Raise ChatStop when the limit is reached."""
        check_cancelled()
        self.provider_messages += 1
        if self.provider_messages % CHAT_PROGRESS_INTERVAL == 0:
            self.database.commit()
            emit("progress", phase="chat", messages=self.provider_messages, stored=self.stored)
        if message is None:
            self.skipped += 1
            return
        if message["time_ms"] >= self.duration_ms:
            self.outside_source += 1
            return
        inserted = self.database.execute("INSERT OR IGNORE INTO messages VALUES (?, ?, ?)",
                                         (message["id"], message["time_ms"], json.dumps(message, ensure_ascii=True)))
        if inserted.rowcount == 0:
            self.duplicates += 1
            return
        self.stored += 1
        if self.limit is not None and self.stored >= self.limit:
            raise ChatStop("limit")

    def write(self, messages: JsonArray) -> None:
        self.database.commit()
        for (value,) in self.database.execute("SELECT value FROM messages ORDER BY time_ms, id"):
            messages.append(json.loads(value))


def twitch_video_metadata_hash() -> str:
    """Read the VideoMetadata persisted-query hash that the installed yt-dlp maintains."""
    twitch = optional_import("yt_dlp.extractor.twitch", "downloads")
    hashes = getattr(getattr(twitch, "TwitchBaseIE", None), "_OPERATION_HASHES", None)
    value = hashes.get("VideoMetadata") if isinstance(hashes, dict) else None
    if not isinstance(value, str) or not re.fullmatch(r"[0-9a-f]{64}", value):
        raise HelperError("missing_dependency",
                          f"yt-dlp {package_version('yt-dlp')} does not provide the Twitch VideoMetadata query hash.",
                          f"Install yt-dlp {MIN_YT_DLP_VERSION} or later: {DOWNLOADS_INSTALL}")
    return value


def twitch_chat(url: str, store: ChatStore, _directory: Path, stack: contextlib.ExitStack) -> None:
    module = optional_import("chat_downloader", "downloads")
    sites = optional_import("chat_downloader.sites.twitch", "downloads")
    errors = optional_import("chat_downloader.errors", "downloads")
    version = package_version("chat-downloader")
    base = getattr(sites, "TwitchChatDownloader", None)
    hashes = getattr(base, "_OPERATION_HASHES", None)
    if (not isinstance(hashes, dict) or "VideoCommentsByOffsetOrCursor" not in hashes
            or not callable(getattr(base, "_session_post", None)) or not callable(getattr(base, "_session_get", None))):
        raise HelperError("missing_dependency",
                          f"chat-downloader {version} does not provide the Twitch replay interface this helper uses.",
                          f"Install chat-downloader {CHAT_DOWNLOADER_VERSION}: {DOWNLOADS_INSTALL}")
    metadata_hash = twitch_video_metadata_hash()

    class MaintainedTwitchChat(base):
        # chat-downloader 0.2.8 ships a retired VideoMetadata hash. Twitch answers it
        # with PERSISTED_QUERY_NOT_FOUND. The comments query hash still works.
        _OPERATION_HASHES = {**hashes, "VideoMetadata": metadata_hash}

        def _session_post(self, url, **kwargs):
            kwargs.setdefault("timeout", CHAT_REQUEST_TIMEOUT_SECONDS)
            return super()._session_post(url, **kwargs)

        def _session_get(self, url, **kwargs):
            kwargs.setdefault("timeout", CHAT_REQUEST_TIMEOUT_SECONDS)
            return super()._session_get(url, **kwargs)

    # No cookies, credential files, or user-controlled helper arguments are passed.
    downloader = module.ChatDownloader()
    stack.callback(downloader.close)
    sessions = getattr(downloader, "sessions", None)
    if not isinstance(sessions, dict):
        raise HelperError("missing_dependency", f"chat-downloader {version} does not expose replay sessions.",
                          f"Install chat-downloader {CHAT_DOWNLOADER_VERSION}: {DOWNLOADS_INSTALL}")
    sessions[base.__name__] = MaintainedTwitchChat(**getattr(downloader, "init_params", {}))
    store.adapter = {"name": "chat-downloader", "version": version, "yt_dlp_version": package_version("yt-dlp"),
                     "video_metadata_query": "yt-dlp TwitchBaseIE"}
    unavailable = tuple(getattr(errors, name) for name in TWITCH_UNAVAILABLE_ERRORS if hasattr(errors, name))
    parsing = tuple(getattr(errors, name) for name in ("ParsingError",) if hasattr(errors, name))
    try:
        # Never use chat-downloader's `timeout`: it ends the whole replay after that many
        # seconds. Interactive retries call termios on stdin and fail without a terminal.
        chat = downloader.get_chat(url=url, message_groups=["messages"], max_attempts=CHAT_RETRY_ATTEMPTS,
                                   retry_timeout=CHAT_RETRY_WAIT_SECONDS, interruptible_retry=False)
        for index, message in enumerate(chat):
            if (index + 1) % 1000 == 0:
                database.commit()
                emit("progress", phase="chat", messages=index + 1)
            normalized = normalize_chat(message, index)
            store.add(normalized)
            if normalized is not None and normalized["time_ms"] >= store.duration_ms:
                raise ChatStop("source_end")  # Twitch returns comments in source-time order.
    except (HelperError, ChatStop):
        raise
    except Exception as exc:
        check_cancelled()
        details = f"{type(exc).__name__}: {exc}"[:16384]
        if isinstance(exc, unavailable):
            raise HelperError("chat_unavailable", "Twitch reports that replay chat is not available for this video.",
                              details) from exc
        if isinstance(exc, parsing):
            raise HelperError("chat_parse_failed", "Twitch returned replay chat data that could not be parsed.",
                              details) from exc
        raise HelperError("chat_provider_error", "The Twitch replay chat request failed.", details) from exc


def chat_offset_ms(value: Any) -> int | None:
    """Parse an exact provider millisecond offset. Return None when it is not an integer."""
    if isinstance(value, bool):
        return None
    if isinstance(value, int):
        return value
    if isinstance(value, str) and re.fullmatch(r"-?[0-9]{1,19}", value):
        return int(value)
    return None


def youtube_runs_text(message: Any) -> str:
    runs = message.get("runs") if isinstance(message, dict) else None
    parts = []
    for run in runs if isinstance(runs, list) else []:
        if not isinstance(run, dict):
            continue
        if isinstance(run.get("text"), str):
            parts.append(run["text"])
        elif isinstance(run.get("emoji"), dict):
            emoji = run["emoji"]
            shortcuts = emoji.get("shortcuts")
            name = shortcuts[0] if isinstance(shortcuts, list) and shortcuts else emoji.get("emojiId")
            if isinstance(name, str):
                parts.append(name)
    return "".join(parts)


def normalize_youtube_action(action: Any) -> tuple[int | None, list[dict | None], int]:
    """Normalize one yt-dlp live_chat JSON line.

    Return the exact replay offset, one entry per chat message (None when the
    message has no usable source time), and the count of non-message actions.
    """
    replay = action.get("replayChatItemAction") if isinstance(action, dict) else None
    if not isinstance(replay, dict):
        return None, [], 1
    offset = chat_offset_ms(replay.get("videoOffsetTimeMsec"))
    usable = offset is not None and 0 <= offset <= 2**63 - 1
    messages: list[dict | None] = []
    ignored = 0
    actions = replay.get("actions")
    for position, inner in enumerate(actions if isinstance(actions, list) else []):
        added = inner.get("addChatItemAction") if isinstance(inner, dict) else None
        item = added.get("item") if isinstance(added, dict) else None
        renderer = next((item[name] for name in YOUTUBE_CHAT_RENDERERS
                         if isinstance(item, dict) and isinstance(item.get(name), dict)), None)
        if renderer is None:
            ignored += 1
            continue
        if not usable:
            messages.append(None)  # Negative offsets are pre-roll chat before the source starts.
            continue
        author_name = renderer.get("authorName")
        author_name = author_name.get("simpleText") if isinstance(author_name, dict) else None
        messages.append(chat_record(str(renderer.get("id") or f"chat-{offset}-{position}"),
                                    renderer.get("authorExternalChannelId"), author_name,
                                    youtube_runs_text(renderer.get("message")), offset,
                                    str(Decimal(offset).scaleb(-3))))
    return offset, messages, ignored


def youtube_fragment_consumer(store: ChatStore):
    def consume(fragment: bytes) -> None:
        check_cancelled()
        offsets = []
        for line in fragment.splitlines():
            if not line.strip():
                continue
            try:
                action = json.loads(line)
            except ValueError as exc:
                raise HelperError("chat_parse_failed", "yt-dlp returned malformed YouTube replay chat data.",
                                  str(exc)[:2048]) from exc
            offset, messages, ignored = normalize_youtube_action(action)
            store.ignored_actions += ignored
            if offset is not None:
                offsets.append(offset)
            for message in messages:
                store.add(message)
        # Replay pages arrive in source-time order. Stop once a whole page is past the source.
        if offsets and min(offsets) >= store.duration_ms:
            raise ChatStop("source_end")
    return consume


class YtDlpLogger:
    """Route yt-dlp messages to bounded diagnostic records."""

    def debug(self, message: str) -> None:
        if not str(message).startswith("[debug] "):
            self.info(message)

    def info(self, message: str) -> None:
        emit("diagnostic", message=str(message)[:2048])

    warning = info
    error = info


def youtube_error(exc: Exception, utils) -> HelperError:
    """Map a yt-dlp failure. Expected extractor errors mean YouTube refused the video."""
    cause = exc.exc_info[1] if isinstance(getattr(exc, "exc_info", None), tuple) else exc
    details = f"{type(exc).__name__}: {exc}"[:16384]
    if isinstance(cause, utils.ExtractorError) and cause.expected:
        return HelperError("chat_unavailable", "YouTube reports that this video is not available.", details)
    return HelperError("chat_provider_error", "The YouTube replay chat request failed.", details)


def youtube_chat(url: str, store: ChatStore, directory: Path, stack: contextlib.ExitStack) -> None:
    yt_dlp = optional_import("yt_dlp", "downloads")
    live_chat = optional_import("yt_dlp.downloader.youtube_live_chat", "downloads")
    version = package_version("yt-dlp")
    base = getattr(live_chat, "YoutubeLiveChatFD", None)
    if base is None or not all(callable(getattr(base, name, None))
                               for name in ("download", "real_download", "_append_fragment", "_finish_frag_download")):
        raise HelperError("missing_dependency",
                          f"yt-dlp {version} does not provide the YouTube replay chat downloader this helper uses.",
                          f"Install yt-dlp {MIN_YT_DLP_VERSION} or later: {DOWNLOADS_INSTALL}")
    store.adapter = {"name": "yt-dlp", "version": version, "subtitle": "live_chat", "format": "json"}
    consume = youtube_fragment_consumer(store)

    class StreamingLiveChatFD(base):
        """Normalize each replay page as it arrives. Raw chat is never kept on disk."""

        def _append_fragment(self, ctx, frag_content):
            try:
                if frag_content:
                    consume(bytes(frag_content))
            except BaseException:
                super()._append_fragment(ctx, b"")
                ctx["dest_stream"].close()  # Retrieval ends here: limit, source end, or cancellation.
                raise
            super()._append_fragment(ctx, b"")  # Removes the page file and keeps yt-dlp state.

        def _finish_frag_download(self, ctx, info_dict):
            ctx["dest_stream"].close()
            self.try_remove(ctx["tmpfilename"])
            return True

    staging = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix=".chat-download-", dir=directory)))
    # No cookies, browser profiles, or configuration files are read. No media is downloaded.
    params = {"logger": YtDlpLogger(), "quiet": True, "noprogress": True, "noplaylist": True, "skip_download": True,
              "writesubtitles": True, "subtitleslangs": ["live_chat"], "subtitlesformat": "json",
              "ignore_no_formats_error": True, "socket_timeout": CHAT_REQUEST_TIMEOUT_SECONDS,
              "retries": CHAT_RETRY_ATTEMPTS - 1, "extractor_retries": CHAT_RETRY_ATTEMPTS - 1,
              "fragment_retries": CHAT_RETRY_ATTEMPTS - 1, "paths": {"home": str(staging)}}
    try:
        ydl = stack.enter_context(yt_dlp.YoutubeDL(params))
        info = ydl.extract_info(url, download=False)
        if not isinstance(info, dict):
            raise HelperError("chat_provider_error", "yt-dlp did not return YouTube video metadata.")
        track = (info.get("requested_subtitles") or {}).get("live_chat")
        if info.get("live_status") in ("is_live", "is_upcoming") or (
                isinstance(track, dict) and track.get("protocol") == "youtube_live_chat"):
            raise HelperError("unsupported_source", "Replay chat is available only after the live stream ends.")
        if not isinstance(track, dict):
            raise HelperError("chat_unavailable", "This YouTube video does not have a chat replay.",
                              f"live_status: {info.get('live_status')}")
        if track.get("protocol") != "youtube_live_chat_replay":
            raise HelperError("chat_provider_error", "yt-dlp returned an unsupported YouTube chat protocol.",
                              str(track.get("protocol"))[:256])
        track = {**track, "video_id": track.get("video_id") or info.get("id")}
        track.setdefault("http_headers", info.get("http_headers"))
        result = StreamingLiveChatFD(ydl, ydl.params).download(str(staging / "replay.live_chat.json"), track,
                                                               subtitle=True)
    except (HelperError, ChatStop):
        raise
    except Exception as exc:
        check_cancelled()
        raise youtube_error(exc, yt_dlp.utils) from exc
    check_cancelled()
    if not (result[0] if isinstance(result, tuple) else result):
        raise HelperError("chat_provider_error", "yt-dlp could not read the YouTube replay chat pages.")


def chat_provider(url: str) -> str:
    host = (urlsplit(url).hostname or "").lower()
    return "twitch" if host in ("twitch.tv", "www.twitch.tv", "m.twitch.tv") else "youtube"


def download_chat(request: dict, directory: Path, stack: contextlib.ExitStack) -> dict:
    url = validate_url(request.get("url"))
    duration_ms = strict_int(request.get("duration_ms"), "duration_ms", 1, 2**63 - 1)
    limit = request.get("limit")
    if limit is not None:
        strict_int(limit, "limit", 1, 10000000)
    provider = chat_provider(url)
    store = ChatStore(directory, stack, duration_ms, limit)
    messages = new_array(stack, directory)
    stop_reason = "complete"
    emit("progress", phase="chat", provider=provider, messages=0)
    try:
        CHAT_ADAPTERS[provider](url, store, directory, stack)
    except ChatStop as stop:
        stop_reason = stop.reason
    store.write(messages)
    return {"chat": messages, "message_count": messages.count, "skipped_without_source_time": store.skipped,
            "duplicate_messages": store.duplicates,
            "skipped_outside_source": store.outside_source,
            "availability": ("available" if messages.count else "outside_source" if store.outside_source
                             else "no_source_time" if store.skipped else "empty_or_unavailable"),
            "limited": limit is not None, "provider_url": url, "chat_delay_ms": 0, "synthetic": False,
            "provider": provider, "provider_messages": store.provider_messages,
            "ignored_provider_actions": store.ignored_actions, "stop_reason": stop_reason,
            "limit_reached": stop_reason == "limit", "adapter": store.adapter}


CHAT_ADAPTERS = {"youtube": youtube_chat, "twitch": twitch_chat}


def run_download(args: list[str]) -> list[str]:
    tail: deque[str] = deque(maxlen=16)
    outputs = []
    process = start_process(args, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    assert process.stdout is not None
    try:
        while line := process.stdout.readline(8192):
            text = line.decode("utf-8", errors="replace").strip()
            tail.append(text[-2048:])
            try:
                parsed = json.loads(text)
            except json.JSONDecodeError:
                parsed = None
            if isinstance(parsed, str):
                outputs.append(parsed)
            elif text:
                emit("diagnostic", message=text[:2048])
        return_code = process.wait()
        if return_code:
            raise HelperError("download_failed", f"yt-dlp exited with code {return_code}.", "\n".join(tail))
        return outputs
    finally:
        process.stdout.close()
        stop_process(process)


def download_vod(request: dict, directory: Path, stack: contextlib.ExitStack) -> dict:
    url = validate_url(request.get("url"))
    optional_import("yt_dlp", "downloads")
    require_program("ffmpeg")
    staging = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix=".download-", dir=directory)))
    args = [sys.executable, "-m", "yt_dlp", "--ignore-config", "--no-playlist", "--no-overwrites",
            "--no-colors", "--newline", "--restrict-filenames", "--write-info-json", "--no-progress",
            "--print", "after_move:%(filepath)j", "--match-filter", "!is_live",
            "--format", VOD_FORMAT,
            "--merge-output-format", "mp4/mkv", "--output", str(staging / "source.%(ext)s"), "--", url]
    emit("progress", phase="download")
    outputs = run_download(args)
    if len(outputs) != 1:
        raise HelperError("download_failed", "yt-dlp did not return one downloaded media path.")
    downloaded = Path(outputs[0]).resolve(strict=True)
    if not downloaded.is_relative_to(staging.resolve()) or not downloaded.is_file():
        raise HelperError("unsafe_output", "yt-dlp returned a path outside its staging directory.")
    info_path = staging / "source.info.json"
    if not info_path.is_file() or info_path.stat().st_size > 32 * 1024 * 1024:
        raise HelperError("download_failed", "yt-dlp did not return bounded video metadata.")
    info = json.loads(info_path.read_text(encoding="utf-8"))
    if info.get("is_live") or info.get("live_status") == "is_live":
        raise HelperError("unsupported_source", "Use a completed VOD instead of a live stream.")
    metadata = probe_metadata(downloaded)
    origin, duration_ms = source_timeline(metadata)
    original_duration_ms = duration_ms
    original_origin = origin
    proxy = None
    if not native_playable(downloaded, metadata):
        proxy = staging / "playback-proxy.mp4"
        create_playback_proxy(downloaded, proxy, metadata, origin, duration_ms)
        proxy_metadata = probe_metadata(proxy)
        if not native_playable(proxy, proxy_metadata):
            raise HelperError("proxy_failed", "The playback proxy is not H.264/AAC MP4.")
        origin, duration_ms = source_timeline(proxy_metadata)
        if abs(duration_ms - original_duration_ms) > 100:
            raise HelperError("proxy_failed", "The playback proxy changed the source duration by more than 100 ms.")
    media_dir = directory / "media"
    media_dir.mkdir(exist_ok=True)
    if media_dir.is_symlink():
        raise HelperError("unsafe_output", "The media output directory cannot be a symbolic link.")
    suffix = downloaded.suffix
    if not re.fullmatch(r"\.[A-Za-z0-9]{1,8}", suffix):
        raise HelperError("unsafe_output", "The downloaded media has an unsupported file extension.")
    destination = media_dir / "source.mp4"
    if destination.exists():
        raise HelperError("output_exists", "The job media output already exists. Start a new job directory.")
    original_path = None
    if proxy:
        original_path = media_dir / ("original" + suffix)
        if original_path.exists():
            raise HelperError("output_exists", "The original media output already exists.")
        os.replace(downloaded, original_path)
        os.replace(proxy, destination)
    else:
        os.replace(downloaded, destination)
    return {"media_path": str(destination), "duration_ms": duration_ms, "title": str(info.get("title") or ""),
            "provider_id": str(info.get("id") or ""), "provider_url": url, "source_start_seconds": str(origin),
            "provider_duration_ms": seconds_to_ms(info["duration"]) if info.get("duration") is not None else None,
            "playback_proxy": proxy is not None, "original_media_path": str(original_path) if original_path else None,
            "original_duration_ms": original_duration_ms, "original_source_start_seconds": str(original_origin),
            "proxy_duration_adjustment_ms": duration_ms - original_duration_ms,
            "synthetic": False}


def native_playable(path: Path, metadata: dict) -> bool:
    streams = metadata.get("streams", [])
    videos = [value for value in streams if value.get("codec_type") == "video"]
    audios = [value for value in streams if value.get("codec_type") == "audio"]
    formats = metadata.get("format", {}).get("format_name", "").split(",")
    return (path.suffix.lower() == ".mp4" and ("mp4" in formats or "mov" in formats) and bool(videos)
            and videos[0].get("codec_name") == "h264"
            and videos[0].get("pix_fmt") in (None, "yuv420p", "yuvj420p")
            and (not audios or audios[0].get("codec_name") == "aac"))


def create_playback_proxy(source: Path, output: Path, metadata: dict, origin: Decimal, duration_ms: int) -> None:
    ffmpeg = require_program("ffmpeg")
    streams = metadata.get("streams", [])
    if not any(value.get("codec_type") == "video" for value in streams):
        raise HelperError("unsupported_source", "The downloaded VOD has no video stream.")
    duration = format(Decimal(duration_ms) / 1000, "f")
    video_filters = (f"setpts=PTS-({format(origin, 'f')})/TB,"
                     f"scale=ceil(iw/2)*2:ceil(ih/2)*2,tpad=stop_mode=clone:stop_duration={duration}")
    args = [ffmpeg, "-nostdin", "-hide_banner", "-loglevel", "error", "-n", "-copyts", "-protocol_whitelist", "file,pipe",
            "-i", str(source), "-map", "0:v:0", "-map", "0:a:0?", "-sn", "-dn", "-map_metadata", "-1",
            "-vf", video_filters, "-c:v", "libx264", "-preset", "veryfast", "-crf", "18", "-pix_fmt", "yuv420p",
            "-fps_mode", "vfr"]
    if any(value.get("codec_type") == "audio" for value in streams):
        # FFmpeg 9.1's default AAC coder can loop on mono 48 kHz audio at
        # 192 kb/s after silence. The fast coder avoids that rate-control loop
        # while keeping the same source-clock padding and internal gaps.
        args += ["-af", audio_filters(origin, duration_ms, 48000), "-c:a", "aac", "-aac_coder", "fast", "-b:a", "192k"]
    args += ["-t", duration, "-movflags", "+faststart", "-progress", "pipe:1", "-nostats", str(output)]
    emit("progress", phase="playback_proxy", duration_ms=duration_ms)
    process = start_process(args, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    assert process.stdout is not None and process.stderr is not None
    diagnostics = BoundedDiagnostics(process.stderr)
    finished = threading.Event()
    progress_lock = threading.Lock()
    last_advance = time.monotonic()
    outcome: list[int | Exception] = []

    def monitor():
        nonlocal last_advance
        counters = {"out_time_us": 0, "frame": 0}
        try:
            while line := process.stdout.readline(8192):
                key, separator, value = line.decode("utf-8", errors="replace").strip().partition("=")
                if separator and key in counters:
                    with contextlib.suppress(ValueError):
                        counter = int(value)
                        if counter > counters[key]:
                            counters[key] = counter
                            with progress_lock:
                                last_advance = time.monotonic()
                        if key == "out_time_us":
                            emit("progress", phase="playback_proxy", processed_ms=min(duration_ms, max(0, counter // 1000)), duration_ms=duration_ms)
            outcome.append(process.wait())
        except Exception as exc:
            outcome.append(exc)
        finally:
            finished.set()

    monitor_thread = threading.Thread(target=monitor, daemon=True)
    monitor_thread.start()
    try:
        while not finished.wait(min(0.25, PROXY_STALL_SECONDS)):
            with progress_lock:
                stalled = time.monotonic() - last_advance >= PROXY_STALL_SECONDS
            if stalled:
                raise HelperError("proxy_stalled", f"ffmpeg playback conversion made no progress for {PROXY_STALL_SECONDS} seconds.", diagnostics.text())
        if isinstance(outcome[0], Exception):
            raise HelperError("proxy_failed", f"Could not read ffmpeg playback progress: {outcome[0]}", diagnostics.text())
        return_code = outcome[0]
        if return_code:
            raise HelperError("proxy_failed", f"ffmpeg playback conversion exited with code {return_code}.", diagnostics.text())
    finally:
        stop_process(process)
        monitor_thread.join(timeout=1)
        process.stdout.close()
        diagnostics.thread.join(timeout=0.2)


def probe_metadata(path: Path) -> dict:
    ffprobe = require_program("ffprobe")
    args = [ffprobe, "-v", "error", "-protocol_whitelist", "file,pipe", "-show_entries",
            "format=start_time,duration,format_name:format_tags=title:stream=codec_type,codec_name,pix_fmt,start_time,duration", "-of", "json", str(path)]
    with tempfile.TemporaryFile() as diagnostics, tempfile.TemporaryFile() as response:
        process = start_process(args, stdout=response, stderr=diagnostics)
        try:
            return_code = process.wait()
            if return_code:
                raise HelperError("probe_failed", f"ffprobe exited with code {return_code}.", diagnostic_tail(diagnostics))
            if response.tell() > MAX_REQUEST_BYTES:
                raise HelperError("probe_failed", "ffprobe returned more than 1 MiB of metadata.")
            response.seek(0)
            metadata = json.load(response)
        finally:
            stop_process(process)
    return metadata


def source_timeline(metadata: dict) -> tuple[Decimal, int]:
    streams = metadata.get("streams", [])
    if not any(value.get("codec_type") in ("audio", "video") for value in streams):
        raise HelperError("unsupported_source", "The source has no audio or video stream.")
    media_format = metadata.get("format", {})
    raw_origin = media_format.get("start_time")
    try:
        if raw_origin is None:
            starts = [Decimal(str(value["start_time"])) for value in streams
                      if value.get("codec_type") in ("audio", "video") and value.get("start_time") is not None]
            origin = min(starts) if starts else Decimal(0)
        else:
            origin = Decimal(str(raw_origin))
        if not origin.is_finite():
            raise InvalidOperation
    except (InvalidOperation, ValueError) as exc:
        raise HelperError("invalid_timestamp", "The source has an invalid container start time.") from exc
    duration = media_format.get("duration")
    formats = media_format.get("format_name", "").split(",")
    if duration is not None and any(name in ("matroska", "webm") for name in formats):
        # Matroska Segment Info duration ends at a segment-relative timestamp;
        # unlike MP4/TS, a positive first timestamp is part of this value.
        duration = Decimal(str(duration)) - origin
    if duration is None:
        ends = [Decimal(str(value.get("start_time", origin))) + Decimal(str(value["duration"])) - origin
                for value in streams if value.get("codec_type") in ("audio", "video") and value.get("duration") is not None]
        if not ends:
            raise HelperError("unknown_duration", "The source does not provide a finite media duration.")
        duration = max(ends)
    duration_ms = seconds_to_ms(duration)
    if not duration_ms:
        raise HelperError("empty_media", "The source has zero duration.")
    if duration_ms * SAMPLE_RATE // 1000 > 2**63 - 1:
        raise HelperError("invalid_timestamp", "The source duration exceeds the supported audio sample count.")
    return origin, duration_ms


def probe_media(request: dict, directory: Path, stack: contextlib.ExitStack) -> dict:
    path = local_input(request)
    metadata = probe_metadata(path)
    origin, duration_ms = source_timeline(metadata)
    media_format = metadata.get("format", {})
    original_origin, original_duration_ms = origin, duration_ms
    playback_path = path
    # Local OBS recordings need the same playback contract as downloaded VODs.
    # Normalize nonzero container origins as well, so player time starts at zero.
    videos = any(value.get("codec_type") == "video" for value in metadata.get("streams", []))
    if videos and (not native_playable(path, metadata) or origin != 0):
        media_dir = directory / "media"
        media_dir.mkdir(exist_ok=True)
        if media_dir.is_symlink():
            raise HelperError("unsafe_output", "The media output directory cannot be a symbolic link.")
        destination = media_dir / "playback-proxy.mp4"
        if destination.exists() or destination.is_symlink():
            raise HelperError("output_exists", "The job playback proxy already exists. Start a new job directory.")
        staging = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix=".playback-", dir=directory)))
        proxy = staging / "playback-proxy.mp4"
        create_playback_proxy(path, proxy, metadata, origin, duration_ms)
        proxy_metadata = probe_metadata(proxy)
        if not native_playable(proxy, proxy_metadata):
            raise HelperError("proxy_failed", "The playback proxy is not H.264/AAC MP4.")
        origin, duration_ms = source_timeline(proxy_metadata)
        if abs(duration_ms - original_duration_ms) > 100:
            raise HelperError("proxy_failed", "The playback proxy changed the source duration by more than 100 ms.")
        os.replace(proxy, destination)
        playback_path = destination
    has_proxy = playback_path != path
    return {"media_path": str(playback_path), "duration_ms": duration_ms,
            "title": str(media_format.get("tags", {}).get("title") or path.name),
            "source_start_seconds": str(origin), "playback_proxy": has_proxy,
            "original_media_path": str(path) if has_proxy else None,
            "original_source_start_seconds": str(original_origin), "original_duration_ms": original_duration_ms,
            "proxy_duration_adjustment_ms": duration_ms - original_duration_ms, "synthetic": False}


def model_download_allowed(request: dict) -> bool:
    value = request.get("allow_model_download", False)
    if not isinstance(value, bool):
        raise HelperError("invalid_request", "allow_model_download must be true or false.")
    return value


def local_model_path(request: dict) -> Path | None:
    value = request.get("model_path")
    if value is None:
        return None
    if not isinstance(value, str) or not Path(value).is_absolute():
        raise HelperError("invalid_request", "model_path must be an absolute local path.")
    return Path(value).resolve(strict=True)


def provenance(request: dict, model_id: str, runtime: str, **params) -> dict:
    return {"model_id": model_id, "revision": request.get("revision") or "local-or-upstream-default",
            "runtime": runtime, "language": request.get("language"), "timestamp_granularity": "word",
            "generation_parameters": params, "synthetic": False}


def timed_words(raw_words: list[dict], offset_ms: int, chunk_ms: int, style: str) -> list[dict]:
    words = []
    previous_end = offset_ms
    tolerance = TIMESTAMP_TAIL_TOLERANCE_MS[style]
    for index, value in enumerate(raw_words):
        if style == "cohere":
            pair = value.get("timestamp")
            if not isinstance(pair, (tuple, list)) or len(pair) != 2:
                raise HelperError("missing_word_timestamps", "Cohere did not return word start and end times.")
            start, end = pair
            text = value.get("text", "")
        else:
            start, end = value.get("start"), value.get("end")
            text = value.get("word", value.get("text", ""))
        start_ms = offset_ms + seconds_to_ms(start)
        end_ms = offset_ms + seconds_to_ms(end)
        original_start_ms, original_end_ms = start_ms, end_ms
        chunk_end = offset_ms + chunk_ms
        correction = None
        if end_ms > chunk_end and index == len(raw_words) - 1 and end_ms <= chunk_end + tolerance:
            start_ms = min(start_ms, chunk_end)
            end_ms = chunk_end
            correction = {"policy": "clamp_final_frame_tail", "original_start_ms": original_start_ms,
                          "original_end_ms": original_end_ms, "chunk_end_ms": chunk_end}
        if original_end_ms < original_start_ms or start_ms < previous_end or end_ms < start_ms or end_ms > chunk_end:
            raise HelperError("invalid_word_timestamps", "The model returned non-monotonic or out-of-range word times.")
        words.append({"text": str(text), "start_ms": start_ms, "end_ms": end_ms,
                      "model_start_seconds": str(start), "model_end_seconds": str(end), "chunk_offset_ms": offset_ms})
        if correction:
            words[-1]["timestamp_correction"] = correction
        previous_end = end_ms
    return words


def transcribe(request: dict, directory: Path, stack: contextlib.ExitStack) -> dict:
    path = local_input(request)
    model_name = request.get("model", "parakeet-v3")
    if isinstance(model_name, str):
        model_name = MODEL_ALIASES.get(model_name, model_name)
    else:
        raise HelperError("invalid_request", "model must be a supported model name.")
    if model_name not in MODEL_IDS:
        raise HelperError("invalid_request", "Choose parakeet-v3, cohere-transcribe-2, or cohere-transcribe-2-nano.")
    chunk_ms = strict_int(request.get("chunk_ms", 30000), "chunk_ms", 1000, 120000)
    allowed = model_download_allowed(request)
    model_path = local_model_path(request)
    model_id = MODEL_IDS[model_name]
    spans = new_array(stack, directory)
    emit("progress", phase="load_model", model_id=model_id, allow_model_download=allowed)
    if model_name == "parakeet-v3":
        if request.get("revision") is not None:
            raise HelperError("invalid_request", "revision applies to Cohere; select an explicit local .nemo file for Parakeet.")
        if model_path is None and not allowed:
            raise HelperError("model_not_provisioned", "Provide a local .nemo model_path, or explicitly allow a model download.")
        nemo = optional_import("nemo.collections.asr", "parakeet")
        torch = optional_import("torch", "parakeet")
        device = request.get("device", "cpu")
        if device not in ("cpu", "cuda", "mps"):
            raise HelperError("invalid_request", "device must be cpu, cuda, or mps.")
        if model_path:
            if not model_path.is_file():
                raise HelperError("invalid_request", "Parakeet model_path must name a local .nemo file.")
            model = nemo.models.ASRModel.restore_from(str(model_path), map_location=device)
        else:
            model = nemo.models.ASRModel.from_pretrained(model_name=model_id, map_location=device)
        model.eval()
        model = model.to(device)
        runtime = "nemo_toolkit/" + importlib.metadata.version("nemo_toolkit")
        scratch = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix=".asr-", dir=directory)))

        def infer(raw: bytes, offset_ms: int, duration_ms: int) -> tuple[str, list[dict], dict]:
            wav_path = scratch / "chunk.wav"
            with wave.open(str(wav_path), "wb") as wav_file:
                wav_file.setnchannels(1)
                wav_file.setsampwidth(2)
                wav_file.setframerate(SAMPLE_RATE)
                wav_file.writeframes(raw)
            with torch.inference_mode():
                output = model.transcribe([str(wav_path)], timestamps=True)
            hypothesis = output[0]
            stamps = getattr(hypothesis, "timestamp", None)
            if not isinstance(stamps, dict) or not isinstance(stamps.get("word"), list):
                raise HelperError("missing_word_timestamps", "NeMo did not return timestamp['word'].")
            return hypothesis.text, timed_words(stamps["word"], offset_ms, duration_ms, "nemo"), {}

        sample_format = "s16le"
        bytes_per_sample = 2
    else:
        transformers = optional_import("transformers", "cohere")
        torch = optional_import("torch", "cohere")
        np = optional_import("numpy", "cohere")
        target = str(model_path) if model_path else model_id
        options = {"local_files_only": not allowed, "trust_remote_code": False}
        if request.get("revision"):
            options["revision"] = str(request["revision"])
        try:
            processor = transformers.AutoProcessor.from_pretrained(target, **options)
            model = transformers.AutoModelForSpeechSeq2Seq.from_pretrained(target, device_map="auto", **options)
        except (OSError, ValueError) as exc:
            raise HelperError("model_not_provisioned", "Cohere could not load. Check the local model and the cohere dependencies.", str(exc)) from exc
        if not hasattr(processor, "apply_transcription_request") or not hasattr(processor, "align_word_timestamps"):
            raise HelperError("unsupported_runtime", "Install the pinned Cohere Transcribe 2 Transformers extra.")
        model.eval()
        runtime = "transformers/" + transformers.__version__
        if not request.get("revision") and getattr(model.config, "_commit_hash", None):
            request = dict(request, revision=model.config._commit_hash)
        transcript_mode = request.get("transcript_mode", "verbatim")
        if transcript_mode not in ("verbatim", "clean"):
            raise HelperError("invalid_request", "transcript_mode must be verbatim or clean.")

        def infer(raw: bytes, offset_ms: int, duration_ms: int) -> tuple[str, list[dict], dict]:
            audio = inference_samples(raw, np)
            inputs = processor.apply_transcription_request(audio, language=request.get("language"), transcript_mode=transcript_mode)
            inputs = inputs.to(model.device, dtype=model.dtype)
            with torch.inference_mode():
                output = model.generate(**inputs, return_alignment_logits=True, do_sample=False, num_beams=1)
            texts = processor.decode(output.sequences, skip_special_tokens=True)
            aligned = processor.align_word_timestamps(texts, output.alignment_logits, inputs["attention_mask"],
                                                       language=request.get("language"), audio_chunk_index=inputs["audio_chunk_index"])
            if len(aligned) != 1:
                raise HelperError("invalid_word_timestamps", "Cohere returned an unexpected audio batch.")
            result = aligned[0]
            return result["text"], timed_words(result["chunks"], offset_ms, duration_ms, "cohere"), {
                "unaligned_words": result.get("unaligned_words", []), "alignment_error": result.get("alignment_error")}

        sample_format = "f32le"
        bytes_per_sample = 4
    frames = 0
    correction_count = 0
    for index, raw in enumerate(pcm_chunks(path, SAMPLE_RATE * chunk_ms // 1000, sample_format, request.get("duration_ms"))):
        offset_ms = frames * 1000 // SAMPLE_RATE
        samples = len(raw) // bytes_per_sample
        duration_ms = (samples * 1000 + SAMPLE_RATE - 1) // SAMPLE_RATE
        emit("progress", phase="transcribe", processed_ms=offset_ms, chunks_processed=index)
        text, words, alignment = infer(raw, offset_ms, duration_ms)
        correction_count += sum("timestamp_correction" in word for word in words)
        if text and not words:
            raise HelperError("missing_word_timestamps", "The model returned speech without usable word times.")
        if text or words:
            span_start = words[0]["start_ms"] if words else offset_ms
            span_end = words[-1]["end_ms"] if words else offset_ms + duration_ms
            if span_end == span_start:
                span_start, span_end = offset_ms, offset_ms + duration_ms
            spans.append({"id": f"span-{index}", "start_ms": span_start, "end_ms": span_end,
                          "text": str(text), "words": words, **alignment})
        frames += samples
        emit("progress", phase="transcribe", processed_ms=frames * 1000 // SAMPLE_RATE,
             chunks_processed=index + 1, spans=spans.count)
    if not frames:
        raise HelperError("empty_audio", "The source contains no audio samples.")
    meta = provenance(request, model_id, runtime, chunk_ms=chunk_ms, sample_rate=SAMPLE_RATE,
                      return_alignment_logits=model_name != "parakeet-v3", timestamps=True,
                      transcript_mode=request.get("transcript_mode", "verbatim"), boundary_policy="independent_nonoverlapping_chunks")
    meta["generation_parameters"]["timestamp_correction_policy"] = {
        "policy": "clamp_final_frame_tail", "tolerance_ms": TIMESTAMP_TAIL_TOLERANCE_MS["nemo" if model_name == "parakeet-v3" else "cohere"],
        "corrected_words": correction_count, "preserve_model_seconds": True}
    if model_name != "parakeet-v3":
        if request.get("language") in ("zh", "ja"):
            meta["timestamp_granularity"] = "token"
        elif request.get("language") is None:
            meta["timestamp_granularity"] = "word_or_token"
    return {"spans": spans, "duration_ms": (frames * 1000 + SAMPLE_RATE - 1) // SAMPLE_RATE, "provenance": meta}


def classify(request: dict, directory: Path, stack: contextlib.ExitStack) -> dict:
    path = local_input(request)
    allowed = model_download_allowed(request)
    model_path = local_model_path(request)
    if model_path is None and not allowed:
        raise HelperError("model_not_provisioned", "Provide a local YAMNet SavedModel model_path, or explicitly allow a model download.")
    threshold = request.get("threshold", 0.3)
    if isinstance(threshold, bool) or not isinstance(threshold, (float, int)) or not math.isfinite(threshold) or not 0 <= threshold <= 1:
        raise HelperError("invalid_request", "threshold must be finite and between 0 and 1.")
    tf = optional_import("tensorflow", "yamnet")
    hub = optional_import("tensorflow_hub", "yamnet")
    np = optional_import("numpy", "yamnet")
    handle = str(model_path) if model_path else "https://tfhub.dev/google/yamnet/1"
    emit("progress", phase="load_model", model_id="google/yamnet/1", allow_model_download=allowed)
    model = hub.load(handle)
    with tf.io.gfile.GFile(model.class_map_path().numpy()) as class_map:
        labels = [row["display_name"] for row in csv.DictReader(class_map)]
    bands = new_array(stack, directory)
    # YAMNet uses 0.96 s patches, a 0.48 s hop, and a 25 ms STFT window.
    # Keep the 975 ms receptive field plus one hop from the previous chunk.
    # Full blocks advance by 48 s, a multiple of 480 ms, so frame origins stay fixed.
    advance_frames = 48 * SAMPLE_RATE
    overlap_frames = 15600  # 0.975 s; one extra STFT tail beyond the 0.96 s patch.
    pending = np.empty(0, dtype=np.float32)
    base_frame = 0
    count = 0

    def process_block(audio, final: bool) -> None:
        nonlocal count
        scores, _embeddings, _spectrogram = model(audio)
        values = scores.numpy()
        for index, row in enumerate(values):
            local_start = index * 7680  # 480 ms in 16 kHz samples.
            if local_start >= len(audio) or (not final and local_start >= advance_frames):
                break
            start_ms = (base_frame + local_start) * 1000 // SAMPLE_RATE
            end_ms = (base_frame + min(local_start + 15360, len(audio))) * 1000 // SAMPLE_RATE
            if end_ms <= start_ms:
                continue
            found = False
            for class_id, score in enumerate(row):
                confidence = float(score)
                if not math.isfinite(confidence) or not 0 <= confidence <= 1:
                    raise HelperError("invalid_inference", "YAMNet returned an invalid confidence.")
                if confidence >= threshold:
                    bands.append({"id": f"yamnet-{count}-{class_id}", "start_ms": start_ms, "end_ms": end_ms,
                                  "class_name": labels[class_id], "class_id": class_id, "confidence": confidence})
                    found = True
            if not found:
                bands.append({"id": f"yamnet-{count}-unknown", "start_ms": start_ms, "end_ms": end_ms,
                              "class_name": "Unknown", "class_id": None, "confidence": 0.0})
            count += 1

    for raw in pcm_chunks(path, advance_frames, "f32le", request.get("duration_ms")):
        audio = inference_samples(raw, np)
        pending = np.concatenate((pending, audio))
        if len(pending) >= advance_frames + overlap_frames:
            process_block(pending[:advance_frames + overlap_frames], False)
            pending = pending[advance_frames:].copy()
            base_frame += advance_frames
            emit("progress", decoded_ms=base_frame * 1000 // SAMPLE_RATE, bands=bands.count)
    if not len(pending):
        raise HelperError("empty_audio", "The source contains no audio samples.")
    process_block(pending, True)
    meta = provenance(request, "google/yamnet/1", "tensorflow/" + tf.__version__, sample_rate=SAMPLE_RATE,
                      threshold=threshold, patch_ms=960, hop_ms=480, block_ms=48000)
    meta["timestamp_granularity"] = "frame"
    return {"bands": bands, "duration_ms": (base_frame + len(pending)) * 1000 // SAMPLE_RATE, "provenance": meta}


OPERATIONS = {"probe-media": probe_media, "waveform": waveform, "download-chat": download_chat, "download-vod": download_vod,
              "transcribe": transcribe, "classify": classify}


def doctor(argv: list[str]) -> int:
    """Report installed dependencies without importing models or downloading files."""
    parser = argparse.ArgumentParser(description=doctor.__doc__)
    parser.add_argument("--native-asr", default="cliptit-asr")
    args = parser.parse_args(argv)
    packages = {}
    for module, distribution in (("yt_dlp", "yt-dlp"), ("chat_downloader", "chat-downloader"),
                                 ("tensorflow", "tensorflow"), ("tensorflow_hub", "tensorflow-hub"),
                                 ("numpy", "numpy"), ("pkg_resources", "setuptools"),
                                 ("nemo", "nemo_toolkit"), ("torch", "torch"),
                                 ("transformers", "transformers"), ("torchaudio", "torchaudio")):
        installed = importlib.util.find_spec(module) is not None
        try:
            version = importlib.metadata.version(distribution) if installed else None
        except importlib.metadata.PackageNotFoundError:
            version = None
        packages[module] = {"installed": installed, "version": version}
    programs = {name: shutil.which(name) for name in ("ffmpeg", "ffprobe")}
    programs["native_asr"] = shutil.which(args.native_asr)
    available = {name: bool(path) for name, path in programs.items()}
    available.update({name: value["installed"] for name, value in packages.items()})
    requirements = {
        "local_media": ("ffmpeg", "ffprobe"),
        "waveform": ("ffmpeg", "ffprobe"),
        "vod_download": ("ffmpeg", "ffprobe", "yt_dlp"),
        "replay_chat": ("chat_downloader",),
        "native_transcription": ("ffmpeg", "ffprobe", "native_asr"),
        "parakeet_python": ("ffmpeg", "ffprobe", "nemo", "torch", "torchaudio"),
        "cohere_python": ("ffmpeg", "ffprobe", "transformers", "torch"),
        "yamnet": ("ffmpeg", "ffprobe", "tensorflow", "tensorflow_hub", "numpy", "pkg_resources"),
    }
    features = {name: {"ready": all(available[item] for item in required),
                       "missing": [item for item in required if not available[item]]}
                for name, required in requirements.items()}
    report = {"format_version": 1, "python": {"executable": sys.executable, "version": sys.version.split()[0]},
              "programs": programs, "packages": packages, "features": features,
              "notes": ["Python 3.12 is the tested environment for optional model adapters.",
                        "Ready means dependencies are installed. Model weights and runtime inference are not checked.",
                        "This check does not download weights or upload recordings."]}
    print(json.dumps(report, ensure_ascii=True, allow_nan=False))
    return 0


def main(argv: list[str] | None = None) -> int:
    arguments = sys.argv[1:] if argv is None else argv
    if arguments and arguments[0] == "doctor":
        return doctor(arguments[1:])
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("operation", choices=OPERATIONS)
    parser.add_argument("--request", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args(argv)
    envelope = {"format_version": FORMAT_VERSION, "kind": KINDS[args.operation], "source_id": ""}
    output = None
    for name in ("SIGINT", "SIGTERM"):
        if hasattr(signal, name):
            signal.signal(getattr(signal, name), cancel)
    try:
        if args.request.stat().st_size > MAX_REQUEST_BYTES:
            raise HelperError("invalid_request", "The helper request exceeds 1 MiB.")
        request = json.loads(args.request.read_text(encoding="utf-8"))
        if not isinstance(request, dict) or type(request.get("format_version")) is not int or request["format_version"] != FORMAT_VERSION:
            raise HelperError("unsupported_version", "The request must use format_version 1.")
        source_id = request.get("source_id")
        if not isinstance(source_id, str) or not source_id or len(source_id) > 256:
            raise HelperError("invalid_request", "source_id must contain 1 to 256 characters.")
        envelope["source_id"] = source_id
        directory_value = request.get("output_dir")
        if not isinstance(directory_value, str) or not Path(directory_value).is_absolute():
            raise HelperError("unsafe_output", "output_dir must be an absolute app-owned job directory.")
        directory = Path(directory_value).resolve(strict=True)
        if not directory.is_dir():
            raise HelperError("unsafe_output", "output_dir must be an existing app-owned job directory.")
        candidate = args.output.absolute()
        if candidate.is_symlink() or candidate.resolve().parent != directory:
            raise HelperError("unsafe_output", "The result file must be directly inside output_dir and cannot be a symbolic link.")
        output = candidate
        emit("started", operation=args.operation, source_id=source_id)
        with contextlib.ExitStack() as stack:
            with library_diagnostics():
                data = OPERATIONS[args.operation](request, directory, stack)
            atomic_result(output, {**envelope, "data": data})
        terminal = {}
        if args.operation == "download-chat":
            terminal = {key: data[key] for key in ("availability", "message_count", "skipped_without_source_time",
                                                   "duplicate_messages", "skipped_outside_source", "limited")}
            terminal["message"] = (f"Replay chat: {data['message_count']} messages; "
                                   f"{data['skipped_outside_source']} outside the source; "
                                   f"{data['skipped_without_source_time']} without source timestamps; "
                                   f"{data['duplicate_messages']} duplicates. Availability: {data['availability']}.")
        emit("complete", operation=args.operation, output_path=str(output), **terminal)
        return 0
    except Exception as exc:
        if isinstance(exc, HelperError):
            error = {"code": exc.code, "message": exc.message, "details": exc.details}
        else:
            error = {"code": "upstream_error", "message": "The media helper failed.", "details": str(exc)[:16384]}
        if output is not None:
            try:
                atomic_result(output, {**envelope, "error": error})
            except OSError:
                pass
        emit("error", **error)
        return 130 if error["code"] == "cancelled" else 1
    finally:
        for process in list(ACTIVE_PROCESSES):
            stop_process(process)


if __name__ == "__main__":
    raise SystemExit(main())
