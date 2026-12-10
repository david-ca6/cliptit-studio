#!/usr/bin/env python3
"""Exercise a built CliptIt binary, its real API, and the FFmpeg job adapter."""

import argparse
import json
import os
from pathlib import Path
import selectors
import signal
import subprocess
import tempfile
import time
from urllib.error import HTTPError
from urllib.request import Request, urlopen


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/debug/cliptit-studio"))
    args = parser.parse_args()
    binary = args.binary.resolve()
    with tempfile.TemporaryDirectory(prefix="cliptit-api-smoke-") as directory:
        root = Path(directory)
        settings = root / "settings.json"
        # Allow cold native process startup on a busy test host. The API must
        # still stay off and the command must exit with an error.
        off = subprocess.run([str(binary), "--headless", "--settings", str(settings)], capture_output=True, text=True, timeout=20)
        assert off.returncode != 0 and off.stdout == "", "headless must not activate the API by default"
        source = root / "source with spaces.mp4"
        subprocess.run(["ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i",
                        "testsrc2=size=320x180:rate=10:duration=4", "-itsoffset", "1", "-f", "lavfi", "-i",
                        "sine=frequency=440:sample_rate=16000:duration=2", "-map", "0:v", "-map", "1:a",
                        "-c:v", "libx264", "-c:a", "aac", str(source)], check=True, timeout=20)
        stderr = root / "stderr.log"
        with stderr.open("w") as logs:
            process = subprocess.Popen([str(binary), "--headless", "--scripting-api", "--demo", "--settings", str(settings)],
                                       stdout=subprocess.PIPE, stderr=logs, text=True,env={**os.environ,"CLIPTIT_JOB_DIR":str(root/"jobs")})
            try:
                selector = selectors.DefaultSelector()
                selector.register(process.stdout, selectors.EVENT_READ)
                assert selector.select(10), "API did not print discovery"
                discovery = json.loads(process.stdout.readline())
                selector.close()
                assert discovery["api_version"] == 1 and len(discovery["token"]) == 64
                assert discovery["url"] == f'http://127.0.0.1:{discovery["port"]}'

                def request(path, body=None, authenticated=True, headers=None):
                    auth = {"Authorization": "Bearer " + discovery["token"]} if authenticated else {}
                    auth.update(headers or {})
                    if body is not None:
                        auth["Content-Type"] = "application/json"
                    req = Request(discovery["url"] + path, data=json.dumps(body).encode() if body is not None else None, headers=auth)
                    try:
                        with urlopen(req, timeout=5) as response:
                            return response.status, json.load(response)
                    except HTTPError as error:
                        return error.code, json.load(error)

                def command(name, **fields):
                    status, response = request("/command", {"command": name, **fields})
                    assert status == 200 and response["ok"], response
                    return response["result"]

                def job(operation, **fields):
                    job_id = command("start_job", request={"operation": operation, **fields})["job_id"]
                    deadline = time.monotonic() + 20
                    while time.monotonic() < deadline:
                        status = command("get_status")
                        found = next(item for item in status["jobs"] if item["id"] == job_id)
                        if found["status"] not in ("running", "queued"):
                            assert found["status"] == "succeeded", found
                            return found
                        time.sleep(0.05)
                    raise AssertionError("job did not finish")

                assert request("/state", authenticated=False)[0] == 401
                assert request("/state", headers={"Origin": "https://example.com"})[0] == 403
                assert request("/state", headers={"Host": "attacker.example"})[0] == 403
                assert request("/commands")[0] == 200
                setup = command("check_setup")
                assert setup["features"]["local_media"]["ready"]
                assert setup["features"]["native_transcription"]["ready"]
                command("seek", position_ms=123456)
                assert command("get_status")["transport"]["position_ms"] == 123456
                hits = command("search", query="duck", source="all")
                assert hits["total"] > 0
                job("probe_media", input_path=str(source), discard_unsaved=True)
                job("waveform", bucket_ms=100)
                state = command("get_state")
                assert state["project"]["duration_ms"] == 4000
                peaks = state["project"]["waveform"]
                assert len(peaks) == 40 and all(item["rms"] < 0.0001 for item in peaks[:9])
                assert all(item["rms"] > 0.05 for item in peaks[11:29])
                project_path = root / "saved.cliptit.json"
                command("save_project", path=str(project_path))
                command("new_project")
                command("load_project", path=str(project_path))
                assert len(command("get_state")["project"]["waveform"]) == 40
                local_mkv = root / "OBS recording.mkv"
                subprocess.run(["ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error", "-i", str(source),
                                "-c", "copy", str(local_mkv)], check=True, timeout=20)
                original_bytes = local_mkv.read_bytes()
                job("probe_media", input_path=str(local_mkv))
                playable = Path(command("get_state")["project"]["media_path"])
                assert playable.suffix == ".mp4" and playable.is_file() and playable != local_mkv
                assert local_mkv.read_bytes() == original_bytes
                job("waveform", bucket_ms=100)
                command("save_project", path=str(project_path))
                command("new_project")
                command("load_project", path=str(project_path))
                assert Path(command("get_state")["project"]["media_path"]) == playable
                permanent = command("get_status")["settings"]
                permanent["scripting_api_enabled"] = True
                command("update_settings", settings=permanent)
                deadline = time.monotonic() + 3
                while time.monotonic() < deadline and not settings.exists():
                    time.sleep(0.05)
                assert json.loads(settings.read_text())["scripting_api_enabled"] is True
            finally:
                if process.poll() is None:
                    process.send_signal(signal.SIGINT)
                    process.wait(timeout=6)
                if process.stdout:
                    process.stdout.close()
            assert process.returncode == 0, stderr.read_text()
        batch_input = root / "batch input.cliptit.json"
        saved = json.loads(project_path.read_text())
        saved["waveform"] = []
        saved["waveform_levels"] = []
        batch_input.write_text(json.dumps(saved))
        batch_output = root / "batch output.cliptit.json"
        batch_args = [str(binary), "--project", str(batch_input), "--settings", str(root / "batch-settings.json"),
                      "--command", json.dumps({"command": "start_job", "request": {"operation": "waveform", "bucket_ms": 100}}),
                      "--wait", "--save", str(batch_output)]
        batch_env = {**os.environ, "CLIPTIT_JOB_DIR": str(root / "batch-jobs")}
        batch = subprocess.run(batch_args, capture_output=True, text=True, timeout=20, env=batch_env)
        assert batch.returncode == 0, batch.stderr
        assert len(batch.stdout.splitlines()) == 1
        batch_result = json.loads(batch.stdout)
        assert batch_result["result"]["status"] == "succeeded"
        assert Path(batch_result["saved_project"]) == batch_output
        assert len(json.loads(batch_output.read_text())["waveform"]) == (saved["duration_ms"] + 99) // 100
        assert json.loads(batch_input.read_text())["waveform"] == []
        failed_output = root / "failed-result.cliptit.json"
        batch_args[-1] = str(failed_output)
        failed = subprocess.run(batch_args, capture_output=True, text=True, timeout=20,
                                env={**batch_env, "CLIPTIT_HELPER": str(root / "missing-helper.py")})
        assert failed.returncode != 0 and not failed_output.exists() and failed.stdout == ""
    print("PASS: API opt-in/auth/Host/Origin, shared seek/search, real media jobs, local MKV proxy, source timing, project round-trip, batch save/failure, settings, shutdown")


if __name__ == "__main__":
    main()
