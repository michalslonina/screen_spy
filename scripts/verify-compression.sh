#!/usr/bin/env bash
# Verify that the archival encoder settings actually compress a static desktop
# and do not collapse real motion. Two controls run on every invocation:
#
#   known-negative (static colour desktop)  -> must encode very small
#   known-positive (per-frame noise)        -> must encode much larger
#
# If either control fails, exit 1 with a loud message: a compression number
# from a broken pipeline is worse than no number.
set -euo pipefail

FRAMES=${FRAMES:-60}
WIDTH=${WIDTH:-640}
HEIGHT=${HEIGHT:-360}
CRF=${CRF:-42}
STATIC_MAX_KIB=${STATIC_MAX_KIB:-80}
NOISE_MIN_KIB=${NOISE_MIN_KIB:-200}
MIN_RATIO=${MIN_RATIO:-8}

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

command -v ffmpeg >/dev/null || fail "ffmpeg is required"
command -v ffprobe >/dev/null || fail "ffprobe is required"

ENCODERS=$(ffmpeg -hide_banner -encoders 2>/dev/null)
if command grep -q 'libvpx-vp9' <<<"$ENCODERS"; then
  ENC=libvpx-vp9
  EXTRA=(-c:v libvpx-vp9 -crf "$CRF" -b:v 0 -g "$((FRAMES + 1))" -keyint_min "$((FRAMES + 1))" -row-mt 1 -deadline good -cpu-used 2 -tune-content screen)
else
  fail "ffmpeg has no libvpx-vp9 encoder; this control verifies the VP9 archive path"
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

static_src="color=c=0x1b2430:s=${WIDTH}x${HEIGHT}:r=1"
noise_src="color=c=black:s=${WIDTH}x${HEIGHT}:r=1"

encode() {
  local src=$1 vf=$2 out=$3
  if [[ -n $vf ]]; then
    ffmpeg -hide_banner -loglevel error -y -f lavfi -i "$src" -vf "$vf" \
      -frames:v "$FRAMES" -an -pix_fmt yuv420p "${EXTRA[@]}" -f webm "$out"
  else
    ffmpeg -hide_banner -loglevel error -y -f lavfi -i "$src" \
      -frames:v "$FRAMES" -an -pix_fmt yuv420p "${EXTRA[@]}" -f webm "$out"
  fi
}

frames_of() {
  ffprobe -v error -count_frames -select_streams v:0 \
    -show_entries stream=nb_read_frames -of csv=p=0 "$1"
}

size_kib() {
  local bytes
  bytes=$(stat -c %s "$1")
  awk -v b="$bytes" 'BEGIN { printf "%.1f", b / 1024 }'
}

encode "$static_src" "" "$tmp/static.webm"
encode "$noise_src" "noise=alls=100:allf=t+u" "$tmp/noise.webm"

for file in "$tmp/static.webm" "$tmp/noise.webm"; do
  [[ -s $file ]] || fail "$(basename "$file") is empty"
  got=$(frames_of "$file")
  [[ $got == "$FRAMES" ]] || fail "$(basename "$file") has $got frames, expected $FRAMES"
  codec=$(ffprobe -v error -select_streams v:0 -show_entries stream=codec_name -of csv=p=0 "$file")
  [[ $codec == vp9 ]] || fail "$(basename "$file") codec is ${codec:-unknown}, expected vp9"
done

static_kib=$(size_kib "$tmp/static.webm")
noise_kib=$(size_kib "$tmp/noise.webm")
ratio=$(awk -v s="$static_kib" -v n="$noise_kib" 'BEGIN { printf "%.1f", n / s }')

echo "encoder:  $ENC (crf $CRF, one keyframe per $FRAMES-frame segment, ${WIDTH}x${HEIGHT}, $FRAMES frames)"
echo "static:   ${static_kib} KiB  (known-negative: must be <= ${STATIC_MAX_KIB} KiB)"
echo "noise:    ${noise_kib} KiB  (known-positive: must be >= ${NOISE_MIN_KIB} KiB)"
echo "ratio:    ${ratio}x       (must be >= ${MIN_RATIO}x)"

awk -v v="$static_kib" -v max="$STATIC_MAX_KIB" 'BEGIN { exit !(v <= max) }' \
  || fail "static control encoded ${static_kib} KiB > ${STATIC_MAX_KIB} KiB; encoder is not exploiting temporal redundancy"
awk -v v="$noise_kib" -v min="$NOISE_MIN_KIB" 'BEGIN { exit !(v >= min) }' \
  || fail "noise control encoded ${noise_kib} KiB < ${NOISE_MIN_KIB} KiB; measurement or encoder is broken"
awk -v r="$ratio" -v min="$MIN_RATIO" 'BEGIN { exit !(r >= min) }' \
  || fail "static/noise ratio ${ratio}x < ${MIN_RATIO}x; compression is far weaker than expected"

echo "PASS: both compression controls satisfied"
