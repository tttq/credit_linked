#!/usr/bin/env bash
# Linux 安装包构建：.deb + .rpm（+ 便携 tar.gz）
#
# 用法:
#   bash packaging/linux/package.sh [版本号]
#   BIN=target/x86_64-unknown-linux-gnu/release/credit-ui bash packaging/linux/package.sh 0.1.2
#
# 依赖:
#   deb: dpkg-deb（Debian/Ubuntu 自带）
#   rpm: rpmbuild（Ubuntu: sudo apt-get install -y rpm）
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

DEB_ARCH="${DEB_ARCH:-amd64}"
PKG_NAME="ai-free-router"
DIST="$ROOT/dist"
WORK="$DIST/linux"

rm -rf "$WORK"
mkdir -p "$WORK"

# ---------------- 公共文件树 ----------------
install -d "$WORK/tree/usr/bin" \
           "$WORK/tree/usr/share/applications" \
           "$WORK/tree/usr/share/icons/hicolor/256x256/apps"
install -m 0755 "$BIN" "$WORK/tree/usr/bin/credit-ui"
install -m 0644 "$ROOT/packaging/linux/ai-free-router.desktop" \
  "$WORK/tree/usr/share/applications/ai-free-router.desktop"
install -m 0644 "$ROOT/packaging/icons/ai-free-router.png" \
  "$WORK/tree/usr/share/icons/hicolor/256x256/apps/ai-free-router.png"

# ---------------- .deb ----------------
if command -v dpkg-deb >/dev/null 2>&1; then
  DEB_ROOT="$WORK/deb-root"
  mkdir -p "$DEB_ROOT"
  cp -R "$WORK/tree/." "$DEB_ROOT/"
  mkdir -p "$DEB_ROOT/DEBIAN"

  SIZE_KB="$(du -sk "$DEB_ROOT/usr" | awk '{print $1}')"
  cat > "$DEB_ROOT/DEBIAN/control" <<EOF
Package: $PKG_NAME
Version: $VERSION
Section: utils
Priority: optional
Architecture: $DEB_ARCH
Installed-Size: $SIZE_KB
Maintainer: AI Free Router <noreply@localhost>
Depends: libxkbcommon0, libxkbcommon-x11-0, libwayland-client0, libwayland-cursor0, libfontconfig1, libfreetype6, libgl1, libegl1, libx11-6, libxcb1, libvulkan1
Recommends: fonts-noto-cjk
Description: AI Free Router - multi-platform AI credit manager and router
 Desktop application that manages accounts, daily check-ins and quotas
 for multiple AI coding tools, and exposes an OpenAI-compatible gateway.
EOF

  cat > "$DEB_ROOT/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database -q /usr/share/applications || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor || true
fi
exit 0
EOF
  cp "$DEB_ROOT/DEBIAN/postinst" "$DEB_ROOT/DEBIAN/postrm"
  chmod 0755 "$DEB_ROOT/DEBIAN/postinst" "$DEB_ROOT/DEBIAN/postrm"

  DEB="$DIST/${PKG_NAME}_${VERSION}_${DEB_ARCH}.deb"
  rm -f "$DEB"
  dpkg-deb --build --root-owner-group "$DEB_ROOT" "$DEB" >/dev/null
  echo "deb -> $DEB"
else
  echo "跳过 .deb：未找到 dpkg-deb" >&2
fi

# ---------------- .rpm ----------------
if command -v rpmbuild >/dev/null 2>&1; then
  RPM_TOP="$WORK/rpmbuild"
  install -d "$RPM_TOP/BUILD" "$RPM_TOP/RPMS" "$RPM_TOP/SOURCES" "$RPM_TOP/SPECS" "$RPM_TOP/SRPMS"
  cp "$BIN" "$RPM_TOP/SOURCES/credit-ui"
  cp "$ROOT/packaging/linux/ai-free-router.desktop" "$RPM_TOP/SOURCES/"
  cp "$ROOT/packaging/icons/ai-free-router.png" "$RPM_TOP/SOURCES/"
  sed "s/@VERSION@/$VERSION/g" "$ROOT/packaging/linux/ai-free-router.spec" > "$RPM_TOP/SPECS/ai-free-router.spec"

  rpmbuild -bb \
    --define "_topdir $RPM_TOP" \
    --define "_sourcedir $RPM_TOP/SOURCES" \
    --define "debug_package %{nil}" \
    "$RPM_TOP/SPECS/ai-free-router.spec" >/dev/null

  find "$RPM_TOP/RPMS" -name '*.rpm' -exec cp {} "$DIST/" \;
  echo "rpm -> $(find "$RPM_TOP/RPMS" -name '*.rpm' -exec basename {} \;)"
else
  echo "跳过 .rpm：未找到 rpmbuild（Ubuntu: sudo apt-get install -y rpm）" >&2
fi

# ---------------- 便携包 ----------------
PORTABLE="$DIST/AI-Free-Router-${VERSION}-linux-x64-portable.tar.gz"
tar -czf "$PORTABLE" -C "$WORK/tree/usr/bin" credit-ui
echo "portable -> $PORTABLE"

echo ""
echo "Linux 安装包已生成:"
ls -lh "$DIST"/*.deb "$DIST"/*.rpm "$PORTABLE" 2>/dev/null | sed 's/^/  /' || true