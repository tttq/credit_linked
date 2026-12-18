#!/usr/bin/env bash
# macOS 安装包构建：AI Free Router.app → .dmg（拖入 Applications）+ .pkg（直接安装）
#
# 用法:
#   bash packaging/macos/package.sh [版本号]
#   BIN=target/aarch64-apple-darwin/release/credit-ui ARCH_LABEL=arm64 \
#     bash packaging/macos/package.sh 0.1.2
#
# 依赖: Xcode Command Line Tools（sips / iconutil / codesign / hdiutil / pkgbuild）
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"

VERSION="${1:-}"
if [ -z "$VERSION" ]; then
  VERSION="$(awk '/^\[workspace\.package\]/{f=1;next} /^\[/{f=0} f && /^version[[:space:]]*=/{gsub(/[",]/,"");print $3;exit}' Cargo.toml)"
fi
[ -n "$VERSION" ] || { echo "无法确定版本号" >&2; exit 1; }

BIN="${BIN:-$ROOT/target/release/credit-ui}"
[ -x "$BIN" ] || { echo "找不到可执行文件: $BIN（先 cargo build --release -p credit-ui）" >&2; exit 1; }

case "${ARCH_LABEL:-$(uname -m)}" in
  arm64|aarch64) ARCH_LABEL=arm64 ;;
  x86_64|amd64|x64) ARCH_LABEL=x64 ;;
  *) ARCH_LABEL="$(uname -m)" ;;
esac

APP_NAME="AI Free Router"
BUNDLE_ID="com.tttq.credit-linked"
EXECUTABLE="credit-ui"
MIN_MACOS="11.0"
DIST="$ROOT/dist"
APP="$DIST/macos/$APP_NAME.app"

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"

cp "$BIN" "$APP/Contents/MacOS/$EXECUTABLE"
chmod +x "$APP/Contents/MacOS/$EXECUTABLE"

# 图标：.ico → .icns（AppIcon.icns 由 CFBundleIconFile=AppIcon 引用）
bash "$ROOT/packaging/macos/make-icns.sh" \
  "$ROOT/crates/credit-ui/assets/app.ico" \
  "$APP/Contents/Resources/AppIcon.icns"

sed -e "s|__VERSION__|$VERSION|g" \
    -e "s|__APP_NAME__|$APP_NAME|g" \
    -e "s|__EXECUTABLE__|$EXECUTABLE|g" \
    -e "s|__BUNDLE_ID__|$BUNDLE_ID|g" \
    -e "s|__MIN_MACOS__|$MIN_MACOS|g" \
    -e "s|__COPYRIGHT__|Copyright © 2026 AI Free Router|g" \
    "$ROOT/packaging/macos/Info.plist" > "$APP/Contents/Info.plist"

printf 'APPL????' > "$APP/Contents/PkgInfo"

# ad-hoc 签名：Apple Silicon 内核拒绝运行未签名的 arm64 可执行文件；
# 无 Developer ID 证书时用 ad-hoc（-），下载后首次启动需右键 → 打开。
codesign --force --deep --sign - --timestamp=none "$APP" >/dev/null
codesign --verify --deep --strict "$APP" >/dev/null

STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT

# ---------- DMG（拖拽安装） ----------
cp -R "$APP" "$STAGE/"
ln -s /Applications "$STAGE/Applications"
DMG="$DIST/AI-Free-Router-${VERSION}-macos-${ARCH_LABEL}.dmg"
rm -f "$DMG"
# 优先 HFS+（兼容旧系统）；在只支持 APFS 的环境回退默认格式
hdiutil create -quiet -fs HFS+ -volname "$APP_NAME" -srcfolder "$STAGE" -ov -format UDZO "$DMG" \
  || hdiutil create -quiet -volname "$APP_NAME" -srcfolder "$STAGE" -ov -format UDZO "$DMG"

# ---------- PKG（安装到 /Applications） ----------
PKGROOT="$STAGE/pkgroot"
mkdir -p "$PKGROOT"
cp -R "$APP" "$PKGROOT/"
PKG="$DIST/AI-Free-Router-${VERSION}-macos-${ARCH_LABEL}.pkg"
rm -f "$PKG"
pkgbuild --root "$PKGROOT" \
  --identifier "$BUNDLE_ID.pkg" \
  --version "$VERSION" \
  --install-location /Applications \
  --ownership recommended \
  "$PKG" >/dev/null

echo ""
echo "macOS 安装包已生成:"
ls -lh "$APP" "$DMG" "$PKG" | sed 's/^/  /'