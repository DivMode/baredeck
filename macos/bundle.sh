#!/bin/sh
# Wraps a built baredeck binary in BareDeck.app, as the release ships it. The
# app runs only once signed with the release identity (src/signature.rs), which
# the release workflow does next. Needs rsvg-convert (librsvg) and iconutil.
# Usage: macos/bundle.sh <binary> <directory to put BareDeck.app in> [<plugins>]
# <plugins> is a folder of <uuid>.sdPlugin folders, as they are installed; they
# go in Contents/Resources/plugins, where the app installs them from (ADR 0006
# decision 7).
set -eu
binary=$1
app=$2/BareDeck.app
plugins=${3:-}
root=$(cd "$(dirname "$0")/.." && pwd)
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$root/Cargo.toml" | head -n 1)

mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$binary" "$app/Contents/MacOS/baredeck"
sed "s/@VERSION@/$version/g" "$root/macos/Info.plist" > "$app/Contents/Info.plist"
if [ -n "$plugins" ]; then
  mkdir -p "$app/Contents/Resources/plugins"
  cp -R "$plugins/." "$app/Contents/Resources/plugins"
fi

# The icon is generated from assets/icon.svg, never committed.
work=$(mktemp -d)
trap 'rm -r "$work"' EXIT
mkdir "$work/baredeck.iconset"
for size in 16 32 128 256 512; do
  rsvg-convert -w "$size" -h "$size" -o "$work/baredeck.iconset/icon_${size}x${size}.png" "$root/assets/icon.svg"
  rsvg-convert -w "$((size * 2))" -h "$((size * 2))" -o "$work/baredeck.iconset/icon_${size}x${size}@2x.png" "$root/assets/icon.svg"
done
iconutil -c icns -o "$app/Contents/Resources/baredeck.icns" "$work/baredeck.iconset"
