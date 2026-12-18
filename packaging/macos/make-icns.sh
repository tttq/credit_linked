#!/usr/bin/env bash
# 把 .ico 转成 macOS .icns（16~1024 全套尺寸）。
# 用法: make-icns.sh <app.ico> <out.icns>
set -euo pipefail

SRC="${1:?usage: make-icns.sh <app.ico> <out.icns>}"
OUT="${2:?usage: make-icns.sh <app.ico> <out.icns>}"

[ -f "$SRC" ] || { echo "icon not found: $SRC" >&2; exit 1; }

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
ICONSET="$TMP/AppIcon.iconset"
mkdir -p "$ICONSET"

# ico 取最大帧（256×256）转 png 作为母版
sips -s format png "$SRC" --out "$TMP/base.png" >/dev/null

for s in 16 32 128 256 512; do
  sips -z "$s" "$s" "$TMP/base.png" --out "$ICONSET/icon_${s}x${s}.png" >/dev/null
  d=$((s * 2))
  sips -z "$d" "$d" "$TMP/base.png" --out "$ICONSET/icon_${s}x${s}@2x.png" >/dev/null
done

iconutil -c icns "$ICONSET" -o "$OUT"
echo "icns -> $OUT"