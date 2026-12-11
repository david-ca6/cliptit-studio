# Local setup and models

The app processes recordings locally. It does not install missing dependencies
or fetch weights at startup. Run only the installation and model commands you
need. No step below uploads a recording.

## Install dependencies from the app

Open **Settings > Check local setup**, then choose an install group. The
dialog shows the result and lists any manual steps that remain.

Each install is one explicit action for one group. Nothing installs at startup,
and no group downloads model weights or touches recordings.

| Group | Action |
| --- | --- |
| `tools` | Install missing FFmpeg/ffprobe and Python 3.12 with uv, Homebrew, or winget. |
| `python` | Create the managed Python 3.12 environment. |
| `downloads` | Install `helpers[downloads]` (yt-dlp, chat-downloader). |
| `yamnet`, `parakeet`, `cohere` | Install that large optional ML extra. |

Package groups install into a managed environment at `python/venv` beside the
settings file (`CLIPTIT_PYTHON_ENV` selects another root). The installer
creates it with an installed Python 3.12, or with `uv venv
--no-python-downloads`, and then runs `pip install` for the selected extra. A
successful install selects that environment for this run and for later runs.
Launcher symlinks are followed to a Python installation before environment
creation. Version-family directory links stay intact for patch upgrades. This
prevents a uv-managed launcher from giving `venv` the wrong standard-library
path. The installer checks pip before reuse and repairs missing pip with bundled
`ensurepip`, without deleting installed packages.
`CLIPTIT_PYTHON` still overrides it. The installer replaces only a directory
that it created. If Python 3.12, uv, Homebrew, and winget are all absent, the
error gives the manual step. On Linux without Homebrew, install FFmpeg with the
system package manager; the app does not run `sudo`.

Scripts use `{"command":"install_dependencies","feature":"downloads"}`. The
result is the refreshed setup report with an `install` summary: each step's
arguments, exit code, and the last 16 KiB of output, plus `manual_steps`. A
step can run for up to one hour. Cancellation and app exit stop the running
step and its process group. Installs refuse to start beside running jobs.
The setup report's `installer` section shows the managed environment, the
package managers found, and a recommended next step.
The installer, setup check, and media helpers share the tool search path. This
includes standard Homebrew and uv directories when the GUI launcher omits them.

## Build and check the helper environment

Install Rust through rustup, CMake, a C/C++ toolchain, FFmpeg, ffprobe, and
Python 3.12. Make `python3.12`, `ffmpeg`, and `ffprobe` available on PATH. The
repository pins Rust 1.100.1. Then run from the repository root:

```sh
cargo build --workspace
python3.12 -m venv .venv
.venv/bin/python -m pip install './helpers[downloads,yamnet]'
export CLIPTIT_PYTHON="$PWD/.venv/bin/python"
./target/debug/cliptit-studio --doctor
./target/debug/cliptit-studio
```

If you use uv, `uv venv --python 3.12 .venv` can replace the environment command.
With uv, use `uv pip install --python .venv/bin/python './helpers[downloads,yamnet]'`
for the package installation. Keep the same `CLIPTIT_PYTHON` setting.

The setup check prints one JSON report. Each feature lists `ready` and
`missing` dependencies. `ready` means installed dependencies, not verified
model weights or recognition accuracy. Settings has the same check. Scripts
can use `{"command":"check_setup"}` over the authenticated API.
The report also lists the optional Python Parakeet and Cohere dependencies.
These are separate from the native GGUF path; native transcription does not
need them. A bare `CLIPTIT_ASR` program name uses PATH for both checks and jobs.
The check bounds its output reads even if a wrapper leaves a pipe open.

Launch the app from the shell where you set `CLIPTIT_PYTHON`. Other launchers
do not inherit that shell setting. The report shows the actual selected Python
executable. This is the first item to check if the app reports a package as
missing after installation.

The downloads and YAMNet extras were installed and exercised with Python
3.12.11 on Apple silicon. The tested YAMNet environment used TensorFlow 2.22.0,
TensorFlow Hub 0.16.1, NumPy 2.5.5, and setuptools 81.0.0. A fresh install
initially failed because `pkg_resources` was absent. The YAMNet extra now
requires setuptools below 82. TF Hub 0.16.1 still imports that removed module.
See the [upstream Hub issue](https://github.com/tensorflow/hub/issues/934) and
[setuptools removal record](https://setuptools.pypa.io/en/latest/history.html#v82-0-0).

## Native speech models

Build both binaries with `cargo build --workspace`. Native GGUF transcription
uses `cliptit-asr` beside `cliptit-studio`; it needs FFmpeg and ffprobe but does
not need TensorFlow, NeMo, or Transformers. Install the Hugging Face CLI only
if you want the download and verification commands below:

```sh
.venv/bin/python -m pip install huggingface_hub==2.5.0
export CLIPTIT_MODEL_DIR="$PWD/.cliptit/models"
```

Each command is an explicit weight download. Choose the models you need:

```sh
.venv/bin/hf download handy-computer/parakeet-tdt-0.6b-v3-gguf \
  parakeet-tdt-0.6b-v3-Q8_0.gguf \
  --revision 85ac09ea12fc4b1112fa76810059364bc6adc9de \
  --local-dir "$CLIPTIT_MODEL_DIR/parakeet-v3"

.venv/bin/hf download handy-computer/cohere-transcribe-2.0-nano-gguf \
  cohere-transcribe-2.0-nano-Q8_0.gguf \
  --revision e964315c3683c5c767418452ccce0819f455ac11 \
  --local-dir "$CLIPTIT_MODEL_DIR/cohere-nano"

.venv/bin/hf download handy-computer/cohere-transcribe-2.0-gguf \
  cohere-transcribe-2.0-Q8_0.gguf \
  --revision c5ee570b152bafdede71a08da15a10526d889209 \
  --local-dir "$CLIPTIT_MODEL_DIR/cohere-2"
```

Verify a downloaded directory against the pinned Hub revision:

```sh
.venv/bin/hf cache verify handy-computer/parakeet-tdt-0.6b-v3-gguf \
  --revision 85ac09ea12fc4b1112fa76810059364bc6adc9de \
  --local-dir "$CLIPTIT_MODEL_DIR/parakeet-v3"
```

Repeat with each selected repository, revision, and local directory. The
command checks downloaded files; files you did not request can remain absent.
The app does not perform this catalog checksum check automatically. GGUF
metadata validation checks model family and timing support before inference.

| Model | File bytes | SHA-256 | License |
| --- | ---: | --- | --- |
| Parakeet v3 Q8_0 | 739508576 | `5859f77944efcd8eafa23a6350731960b2b55b2203df51f319665c807d802cc7` | CC BY 4.0 |
| Cohere 2 Nano Q8_0 | 527797280 | `2afb16bce03e75f2c25aefc3dbc0eaba8734a98a6ddb3bba50147d6b6fcbcd89` | Apache-2.0 |
| Cohere 2 Q8_0 | 2352361856 | `5541edf296d1c2eac72aa299d653ad750dc1161c8986e1a3df560c3f1507d9ca` | Apache-2.0 |

In **Import source > Transcribe**, select the matching family and enter the
absolute GGUF path. Keep download consent off for local GGUF files. After
completion, click words to seek, search the transcript, and save the project.

## YAMNet

Install the YAMNet extra and check setup first. In **Audio classes**, enter a
local SavedModel directory. Alternatively, leave the path empty and explicitly
enable the download control for that action. The helper can then fetch
`https://tfhub.dev/google/yamnet/1` into TensorFlow Hub's local cache.

YAMNet runs on the source clock at 16 kHz. Its class bands appear behind the
waveform. The class legend exposes confidence; `Unknown` means that no class
meets the selected threshold. These are model classifications, not clip scores.

## Recorded verification and limits

Real Parakeet v3, Cohere 2, and Cohere 2 Nano ran on the same short generated
English speech fixture through the pinned native Metal backend. Each returned
28 native timed words. The two downloaded GGUF hashes matched the catalog.
Real YAMNet also produced class bands from the fixture after the dependency
fix above. These checks establish local integration on this machine. They do
not establish accuracy on VTuber speech or long-source speed and memory use.

Live YouTube/Twitch acquisition, longer model runs, and audible native-player
checks remain separate acceptance work. See [validation.md](validation.md).

ELI5 TL;DR: Check the tools first. Download a model only when you choose to.
Give the app its local model path, run analysis, and save the results.

Installers hold an OS file lock for the managed environment. A second app
process must wait or retry after the first installation finishes. The lock file
stays in place so a running lock cannot become detached from its path.
Windows installer process-tree cleanup is not validated; use the manual setup
steps on Windows. Automated cancellation is validated on macOS and Linux.

An environment is recreated only when the directory contains CliptIt's own
creation marker. An old install-attempt record in the parent directory does
not authorize replacement of a directory created later by the user. A timed-out
or failed-to-start interpreter probe leaves the existing environment intact.

Installation and the final setup check have separate outcomes. A completed
install remains complete if the final check fails or is cancelled. The dialog
clears the previous readiness report and offers a recheck. Scripts can inspect
`install.status` and `setup_check.status` separately.
