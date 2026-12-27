#!/bin/sh
set -eu
cd "$(dirname "$0")"

cargo build --release

app="Codex 项目排序.app"
out="$app/Contents"
rm -rf "$app"
mkdir -p "$out/MacOS" "$out/Resources"
cp Info.plist "$out/Info.plist"
cp target/release/codex-project-sort "$out/MacOS/codex-project-sort"

if [ -f "assets/MenuBarIcon.png" ]; then
  cp assets/MenuBarIcon.png "$out/Resources/MenuBarIcon.png"
fi
if [ -f "assets/MenuBarIcon@2x.png" ]; then
  cp assets/MenuBarIcon@2x.png "$out/Resources/MenuBarIcon@2x.png"
fi

if [ -f "assets/AppIcon.png" ]; then
  iconset="$(mktemp -d)/AppIcon.iconset"
  mkdir -p "$iconset"
  for sz in 16 32 128 256 512; do
    sips -z "$sz" "$sz" "assets/AppIcon.png" --out "$iconset/icon_${sz}x${sz}.png" >/dev/null
    sz2=$((sz * 2))
    sips -z "$sz2" "$sz2" "assets/AppIcon.png" --out "$iconset/icon_${sz}x${sz}@2x.png" >/dev/null
  done
  iconutil -c icns "$iconset" -o "$out/Resources/AppIcon.icns"
  rm -rf "$(dirname "$iconset")"
fi

codesign --force --sign - "$app"
codesign --verify "$app"
echo "Built $app successfully"
