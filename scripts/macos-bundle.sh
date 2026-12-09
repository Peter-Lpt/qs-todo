#!/usr/bin/env bash
# 把 qs-app 的裸二进制包成可双击的 target/qs-todo.app。
#
# 裸 target/debug/qs-app 跑起来也可以（src/macos.rs 会在运行期设置 Dock 图标与菜单栏状态项），
# 但有 .app 之后 Finder / Dock / 右键菜单 / 图标缓存都更接近正式产品。
# 幂等：每次删掉旧 .app 重建。
#
# 用法：
#   scripts/macos-bundle.sh                 # 包 target/debug/qs-app
#   scripts/macos-bundle.sh path/to/qs-app  # 包指定二进制（例如 target/release/qs-app）
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${1:-$ROOT/target/debug/qs-app}"
APP="$ROOT/target/qs-todo.app"
ASSETS="$ROOT/crates/qs-app/assets"
VERSION="${QS_TODO_VERSION:-0.1.0}"

if [[ ! -x "$BIN" ]]; then
  echo "error: 找不到可执行文件 $BIN（先 cargo build -p qs-app）" >&2
  exit 1
fi
for px in 16 32 64 128 256 512; do
  if [[ ! -f "$ASSETS/app-icon-$px.png" ]]; then
    echo "error: 缺少 $ASSETS/app-icon-$px.png（先 python3 scripts/gen-app-icon.py）" >&2
    exit 1
  fi
done
command -v iconutil >/dev/null || { echo "error: 需要 macOS 的 iconutil" >&2; exit 1; }

echo "==> 重建 $APP"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"

ICONSET="$(mktemp -d)/AppIcon.iconset"
mkdir -p "$ICONSET"
cp "$ASSETS/app-icon-16.png"  "$ICONSET/icon_16x16.png"
cp "$ASSETS/app-icon-32.png"  "$ICONSET/icon_16x16@2x.png"
cp "$ASSETS/app-icon-32.png"  "$ICONSET/icon_32x32.png"
cp "$ASSETS/app-icon-64.png"  "$ICONSET/icon_32x32@2x.png"
cp "$ASSETS/app-icon-128.png" "$ICONSET/icon_128x128.png"
cp "$ASSETS/app-icon-256.png" "$ICONSET/icon_128x128@2x.png"
cp "$ASSETS/app-icon-256.png" "$ICONSET/icon_256x256.png"
cp "$ASSETS/app-icon-512.png" "$ICONSET/icon_256x256@2x.png"
cp "$ASSETS/app-icon-512.png" "$ICONSET/icon_512x512.png"
cp "$ASSETS/app-icon.png"     "$ICONSET/icon_512x512@2x.png"
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/AppIcon.icns"

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>qs-todo</string>
    <key>CFBundleDisplayName</key>
    <string>qs-todo</string>
    <key>CFBundleIdentifier</key>
    <string>com.qstodo.app</string>
    <key>CFBundleExecutable</key>
    <string>qs-app</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${VERSION}</string>
    <key>LSMinimumSystemVersion</key>
    <string>12.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSPrincipalClass</key>
    <string>NSApplication</string>
</dict>
</plist>
PLIST

cp "$BIN" "$APP/Contents/MacOS/qs-app"
chmod +x "$APP/Contents/MacOS/qs-app"

# 本地 ad-hoc 签名，避免 macOS 对修改过的 bundle 报「已损坏」。
codesign --force --sign - "$APP" >/dev/null 2>&1 || echo "note: ad-hoc codesign 跳过（不影响本机运行）"

echo "==> 完成：$APP"
echo "    open \"$APP\""
