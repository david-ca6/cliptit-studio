# Third-party notices

CliptIt Studio uses Rune for native UI and transcribe.cpp for local speech recognition. Both are MIT licensed. Native audio chunking and session lifecycle code adapt ideas and small portions of HEX, also MIT licensed. The upstream license texts are in `licenses/`.

- Rune: https://github.com/anomalyco/rune, revision `6aa5403addb5a41bc521a2ec8248a07d9ca768ec`.
- HEX: https://github.com/anomalyco/hex, revision `68f866e9c77bfd86b2b4b6d32f6a9fc207768a78`.
- transcribe.cpp: https://github.com/anomalyco/transcribe.cpp, revision `48a100638f108a5c65ebce08658fb05a08cdf000`. Its distribution includes the ggml license notices.
- IBM Plex Sans: Copyright IBM Corp. Licensed under the SIL Open Font License 1.1. The full license is in `assets/fonts/OFL.txt`.
- Bangers: Copyright 2010 The Bangers Project Authors. SIL Open Font License 1.1 in `assets/fonts/Bangers-OFL.txt`.
- Lilita One: Copyright 2011 Juan Montoreano. SIL Open Font License 1.1 in `assets/fonts/LilitaOne-OFL.txt`.

Model weights are not included. Cohere Transcribe 2 and Nano use Apache-2.0. Parakeet TDT v2/v3 use CC-BY-4.0. Parakeet Unified uses the NVIDIA Open Model License. Google YAMNet uses Apache-2.0. Check the selected model's license before distributing its weights.

Optional Python packages have their own licenses. FFmpeg, ffprobe, and yt-dlp are external executables. Their host installation and codec choices determine their applicable licenses. CliptIt Studio does not link FFmpeg libraries.
