#!/usr/bin/env bash
# Generate the synthetic H.264/AAC test clip used for publish/transcode checks.
#
# The clip is produced entirely by ffmpeg from lavfi sources (testsrc2 video +
# 440 Hz sine audio). It contains no third-party media, so it carries no
# upstream license; it is released under CC0 1.0 / the repository license,
# whichever you prefer.
#
# Usage: ./sim/make_fixtures.sh [output.mp4]
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="${1:-${ROOT}/sim/fixtures/synthetic-h264.mp4}"

command -v ffmpeg >/dev/null 2>&1 || { echo "ffmpeg is required" >&2; exit 1; }
mkdir -p "$(dirname "${OUT}")"

ffmpeg -y -hide_banner -loglevel error \
  -f lavfi -i "testsrc2=size=320x240:rate=30" \
  -f lavfi -i "sine=frequency=440:sample_rate=44100" \
  -t 5 \
  -c:v libx264 -preset veryfast -profile:v main -pix_fmt yuv420p -g 30 -crf 28 \
  -c:a aac -b:a 64k -ac 1 \
  -movflags +faststart -map_metadata -1 -fflags +bitexact -flags:v +bitexact -flags:a +bitexact \
  "${OUT}"

echo "wrote ${OUT} ($(wc -c <"${OUT}") bytes)"
