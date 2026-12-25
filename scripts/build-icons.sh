#!/bin/sh
# The SVG is canonical. Render each representation directly at the target size.
set -eu
cd "$(dirname "$0")/../resources/icons"
resvg SmartZip.svg SmartZip.png
[ "$(uname)" = Darwin ] || exit 0
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
setdir="$tmp/SmartZip.iconset"
mkdir "$setdir"
for size in 16 32 128 256 512; do
    resvg -w "$size" SmartZip.svg "$setdir/icon_${size}x${size}.png"
    resvg -w "$((2*size))" SmartZip.svg "$setdir/icon_${size}x${size}@2x.png"
done
iconutil -c icns "$setdir" -o SmartZip.icns
