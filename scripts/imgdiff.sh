#!/usr/bin/env bash
# Prints how many pixels differ between two images. It counts the pixels whose largest
# R/G/B difference is more than THRESH percent of full scale. The default is 2, which
# means more than 5/255, and 0 counts every pixel that differs at all. It does not use
# ImageMagick's AE metric, which reports a sum of normalised error, not a pixel count.
# Exits 2 with a message on stderr (nothing on stdout) when a file is missing, the images
# differ in size, or the crop is not inside the images.
#   scripts/imgdiff.sh A.png B.png [WxH+X+Y] [THRESH]
#   IMGDIFF_MAX=1 scripts/imgdiff.sh A B [CROP]   # the largest channel difference, 0..255
set -euo pipefail
a=${1:?A.png} b=${2:?B.png} crop=${3:-} t=${4:-2}
die() {
  echo "imgdiff: $*" >&2
  exit 2
}
[[ -f $a ]] || die "missing $a"
[[ -f $b ]] || die "missing $b"
size_a=$(magick identify -format '%w %h' "$a[0]") || die "unreadable $a"
size_b=$(magick identify -format '%w %h' "$b[0]") || die "unreadable $b"
[[ $size_a == "$size_b" ]] || die "sizes differ: $a is ${size_a/ /x}, $b is ${size_b/ /x}"
read -r w h <<<"$size_a"
args=()
if [[ -n $crop ]]; then
  [[ $crop =~ ^([0-9]+)x([0-9]+)\+([0-9]+)\+([0-9]+)$ ]] || die "bad crop $crop (want WxH+X+Y)"
  cw=${BASH_REMATCH[1]} ch=${BASH_REMATCH[2]} cx=${BASH_REMATCH[3]} cy=${BASH_REMATCH[4]}
  ((cw > 0 && ch > 0 && cx + cw <= w && cy + ch <= h)) || die "crop $crop is not inside the ${w}x${h} images"
  args=(-crop "$crop" +repage)
fi
[[ $t =~ ^[0-9]+([.][0-9]+)?$ ]] || die "bad threshold $t"
diff=(magick \( "$a[0]" "${args[@]}" -alpha off \) \( "$b[0]" "${args[@]}" -alpha off \)
  -compose difference -composite -separate -evaluate-sequence max)
if [[ -n ${IMGDIFF_MAX:-} ]]; then
  "${diff[@]}" -format '%[fx:round(maxima*255)]' info:
else
  "${diff[@]}" -threshold "$t%" -format '%[fx:round(mean*w*h)]' info:
fi
echo
