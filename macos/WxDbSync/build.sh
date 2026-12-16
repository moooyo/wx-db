#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
APP_SRC="$ROOT_DIR/macos/WxDbSync"
OUT_APP="${1:-/Applications/WxDbSync.app}"
STAGE_DIR="$(mktemp -d)"
trap 'rm -rf "$STAGE_DIR"' EXIT

echo "1. Ensuring release wx-db CLI binary is built..."
export PATH="$HOME/.cargo/bin:$PATH"
(cd "$ROOT_DIR" && cargo build --release --locked --offline --bin wx-db)

APP_BUNDLE="$STAGE_DIR/WxDbSync.app"
mkdir -p "$APP_BUNDLE/Contents/MacOS" "$APP_BUNDLE/Contents/Resources"
cp "$APP_SRC/Info.plist" "$APP_BUNDLE/Contents/Info.plist"
install -m 755 "$ROOT_DIR/target/release/wx-db" "$APP_BUNDLE/Contents/MacOS/wx-db"

echo "2. Generating native macOS app icon from assets/logo.png..."
ICONSET="$STAGE_DIR/AppIcon.iconset"
mkdir -p "$ICONSET"
swift - "$ROOT_DIR/assets/logo.png" "$ICONSET" << 'SWIFT'
import AppKit
import Foundation

let srcPath = CommandLine.arguments[1]
let outDir = CommandLine.arguments[2]
guard let srcImg = NSImage(contentsOfFile: srcPath),
      let srcCg = srcImg.cgImage(forProposedRect: nil, context: nil, hints: nil) else {
    fputs("Failed to load icon source: \(srcPath)\n", stderr)
    exit(1)
}

let specs: [(String, Int)] = [
    ("icon_16x16.png", 16),
    ("icon_16x16@2x.png", 32),
    ("icon_32x32.png", 32),
    ("icon_32x32@2x.png", 64),
    ("icon_128x128.png", 128),
    ("icon_128x128@2x.png", 256),
    ("icon_256x256.png", 256),
    ("icon_256x256@2x.png", 512),
    ("icon_512x512.png", 512),
    ("icon_512x512@2x.png", 1024),
]

for (name, px) in specs {
    let rep = NSBitmapImageRep(
        bitmapDataPlanes: nil,
        pixelsWide: px,
        pixelsHigh: px,
        bitsPerSample: 8,
        samplesPerPixel: 4,
        hasAlpha: true,
        isPlanar: false,
        colorSpaceName: .deviceRGB,
        bytesPerRow: 0,
        bitsPerPixel: 0
    )!
    rep.size = NSSize(width: px, height: px)
    NSGraphicsContext.saveGraphicsState()
    let nsCtx = NSGraphicsContext(bitmapImageRep: rep)!
    nsCtx.imageInterpolation = .high
    NSGraphicsContext.current = nsCtx
    let cgCtx = nsCtx.cgContext
    // Apple macOS HIG icon grid: 824x824 squircle centered on 1024x1024 canvas (~9.77% margin)
    let inset = CGFloat(px) * (100.0 / 1024.0)
    let dst = CGRect(x: inset, y: inset, width: CGFloat(px) - inset * 2, height: CGFloat(px) - inset * 2)
    if px >= 64 {
        cgCtx.setShadow(
            offset: CGSize(width: 0, height: -CGFloat(px) * 0.012),
            blur: CGFloat(px) * 0.024,
            color: NSColor.black.withAlphaComponent(0.24).cgColor
        )
    }
    cgCtx.draw(srcCg, in: dst)
    NSGraphicsContext.restoreGraphicsState()
    let data = rep.representation(using: .png, properties: [:])!
    try data.write(to: URL(fileURLWithPath: "\(outDir)/\(name)"))
}
SWIFT
iconutil -c icns "$ICONSET" -o "$APP_BUNDLE/Contents/Resources/AppIcon.icns"

echo "3. Compiling SwiftUI Liquid Glass desktop app..."
PLUGIN_FLAGS=()
if [ -d "/Applications/Xcode.app/Contents/Developer" ]; then
  export DEVELOPER_DIR="/Applications/Xcode.app/Contents/Developer"
  PLUGIN_DIR="$DEVELOPER_DIR/Platforms/MacOSX.platform/Developer/usr/lib/swift/host/plugins"
  if [ -d "$PLUGIN_DIR" ]; then
    PLUGIN_FLAGS=(-plugin-path "$PLUGIN_DIR")
  fi
fi
xcrun swiftc -O -parse-as-library \
  -target arm64-apple-macosx26.0 \
  -sdk "$(xcrun --show-sdk-path)" \
  "${PLUGIN_FLAGS[@]}" \
  "$APP_SRC/Sources/Models.swift" \
  "$APP_SRC/Sources/SyncManager.swift" \
  "$APP_SRC/Sources/Views.swift" \
  -o "$APP_BUNDLE/Contents/MacOS/WxDbSync"

echo "4. Signing bundle..."
IDENTITY="${SIGN_IDENTITY:-}"
if [ -z "$IDENTITY" ]; then
  IDENTITY="$(security find-identity -v -p codesigning 2>/dev/null \
    | awk -F'"' '/Developer ID Application:|Apple Development:/ {print $2; exit}')"
fi
if [ -n "$IDENTITY" ]; then
  echo "   Using signing identity: $IDENTITY"
  codesign --force --options runtime --sign "$IDENTITY" "$APP_BUNDLE/Contents/MacOS/wx-db"
  codesign --force --options runtime --sign "$IDENTITY" "$APP_BUNDLE"
else
  echo "   No Apple signing certificate found; falling back to ad-hoc signature"
  codesign --force --deep --sign - "$APP_BUNDLE"
fi

echo "5. Installing to $OUT_APP..."
rm -rf "$OUT_APP"
cp -R "$APP_BUNDLE" "$OUT_APP"
echo "Done: $OUT_APP"
